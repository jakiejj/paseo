// Form model for adding a host by et:// address. Plain TypeScript; the sheet renders state and
// dispatches intent. Native work (host-key probe, keychain, connect) comes in as `deps` so the
// flow is testable without a device.

import { type EtAddress, parseEtAddress } from "@/rust-host/et/et-address";
import type { EtClientKey, ImportKeyError } from "@/rust-host/et/et-credentials";
import type { EtPairing } from "./et-pairing";

export interface EtHostKeyInfo {
  blob: Uint8Array;
  keyType: string;
  fingerprint: string;
  pin: "unpinned" | "match" | "mismatch";
}

export interface AddEtHostDeps {
  loadKey(): Promise<EtClientKey | null>;
  generateKey(): Promise<EtClientKey>;
  importKey(input: {
    privateKey: string;
    passphrase: string | null;
  }): Promise<{ ok: true; key: EtClientKey } | { ok: false; error: ImportKeyError }>;
  probeHostKey(address: EtAddress): Promise<EtHostKeyInfo>;
  trustHostKey(address: EtAddress, blob: Uint8Array): Promise<void>;
  /** Connects, saves the host and returns its id. Throws an error with a user-facing message. */
  connect(addressText: string): Promise<{ serverId: string }>;
}

export type AddEtHostKeyState =
  | { status: "loading" }
  | { status: "missing" }
  | { status: "ready"; publicKeyLine: string }
  | { status: "error"; detail: string };

export type AddEtHostError =
  | { kind: "addressRequired" }
  | { kind: "invalidAddress"; detail: string }
  | { kind: "userRequired" }
  | { kind: "keyRequired" }
  | { kind: "hostKeyMismatch" }
  | { kind: "connectFailed"; detail: string };

export type AddEtHostPhase =
  | { kind: "edit" }
  | { kind: "probing" }
  | { kind: "confirm"; keyType: string; fingerprint: string; mismatch: boolean }
  | { kind: "connecting" };

export interface AddEtHostState {
  key: AddEtHostKeyState;
  keyBusy: boolean;
  importOpen: boolean;
  importError: ImportKeyError | null;
  phase: AddEtHostPhase;
  error: AddEtHostError | null;
  /** Inputs are locked while a key action, probe or connect runs. */
  busy: boolean;
}

export interface AddEtHostForm {
  getState(): AddEtHostState;
  subscribe(listener: () => void): () => void;
  /** Committed text, for an input that remounts (after the host-key prompt). */
  inputs(): { address: string; importText: string };
  setAddress(value: string): void;
  setImportText(value: string): void;
  setImportPassphrase(value: string): void;
  openImport(): void;
  cancelImport(): void;
  submitImport(): Promise<void>;
  generateKey(): Promise<void>;
  submit(): Promise<void>;
  trustHostKey(): Promise<void>;
  rejectHostKey(): void;
  close(): void;
}

function sameBytes(a: Uint8Array, b: Uint8Array): boolean {
  return a.length === b.length && a.every((byte, i) => byte === b[i]);
}

function errorDetail(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export function openAddEtHostForm(
  deps: AddEtHostDeps,
  onSaved: (result: { serverId: string }) => void,
  /** An address another form handed over (Add cluster given an et:// address). */
  initialAddress = "",
  /**
   * A pairing from a `paseo-et` QR code. Its address fills the form, a client key is generated
   * when the device has none, and the host key it carries is pinned without a prompt.
   */
  pairing?: EtPairing,
): AddEtHostForm {
  let address = pairing?.address ?? initialAddress;
  let importText = "";
  let importPassphrase = "";
  let pending: { address: EtAddress; text: string; blob: Uint8Array } | null = null;
  let closed = false;
  let base: Omit<AddEtHostState, "busy"> = {
    key: { status: "loading" },
    keyBusy: false,
    importOpen: false,
    importError: null,
    phase: { kind: "edit" },
    error: null,
  };
  let state: AddEtHostState = derive(base);
  const listeners = new Set<() => void>();

  function derive(next: Omit<AddEtHostState, "busy">): AddEtHostState {
    return { ...next, busy: next.keyBusy || next.phase.kind !== "edit" };
  }

  function publish(patch: Partial<Omit<AddEtHostState, "busy">>) {
    if (closed) return;
    base = { ...base, ...patch };
    state = derive(base);
    for (const listener of listeners) listener();
  }

  function keyState(key: EtClientKey | null): AddEtHostKeyState {
    return key ? { status: "ready", publicKeyLine: key.publicKeyLine } : { status: "missing" };
  }

  async function loadOrGenerateKey(): Promise<EtClientKey | null> {
    const key = await deps.loadKey();
    if (key || !pairing) return key;
    return deps.generateKey();
  }

  void loadOrGenerateKey().then(
    (key) => publish({ key: keyState(key) }),
    (error) => publish({ key: { status: "error", detail: errorDetail(error) } }),
  );

  async function connect(text: string) {
    publish({ phase: { kind: "connecting" }, error: null });
    try {
      const result = await deps.connect(text);
      if (closed) return;
      publish({ phase: { kind: "edit" } });
      onSaved(result);
    } catch (error) {
      publish({
        phase: { kind: "edit" },
        error: { kind: "connectFailed", detail: errorDetail(error) },
      });
    }
  }

  return {
    getState: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    inputs: () => ({ address, importText }),
    setAddress(value) {
      address = value;
    },
    setImportText(value) {
      importText = value;
    },
    setImportPassphrase(value) {
      importPassphrase = value;
    },
    openImport() {
      if (state.busy) return;
      importText = "";
      importPassphrase = "";
      publish({ importOpen: true, importError: null });
    },
    cancelImport() {
      if (state.busy) return;
      publish({ importOpen: false, importError: null });
    },
    async submitImport() {
      if (state.busy) return;
      publish({ keyBusy: true, importError: null });
      try {
        const result = await deps.importKey({
          privateKey: importText,
          passphrase: importPassphrase === "" ? null : importPassphrase,
        });
        if (result.ok) {
          importText = "";
          importPassphrase = "";
          publish({ keyBusy: false, importOpen: false, key: keyState(result.key) });
        } else {
          publish({ keyBusy: false, importError: result.error });
        }
      } catch (error) {
        publish({ keyBusy: false, key: { status: "error", detail: errorDetail(error) } });
      }
    },
    async generateKey() {
      if (state.busy) return;
      publish({ keyBusy: true });
      try {
        const key = await deps.generateKey();
        publish({ keyBusy: false, importOpen: false, key: keyState(key) });
      } catch (error) {
        publish({ keyBusy: false, key: { status: "error", detail: errorDetail(error) } });
      }
    },
    async submit() {
      if (state.busy) return;
      const text = address.trim();
      if (!text) {
        publish({ error: { kind: "addressRequired" } });
        return;
      }
      const parsed = parseEtAddress(text);
      if (!parsed.ok) {
        publish({ error: { kind: "invalidAddress", detail: parsed.error } });
        return;
      }
      if (parsed.address.user === null) {
        publish({ error: { kind: "userRequired" } });
        return;
      }
      if (state.key.status !== "ready") {
        publish({ error: { kind: "keyRequired" } });
        return;
      }
      publish({ phase: { kind: "probing" }, error: null });
      let probe: EtHostKeyInfo;
      try {
        probe = await deps.probeHostKey(parsed.address);
      } catch (error) {
        publish({
          phase: { kind: "edit" },
          error: { kind: "connectFailed", detail: errorDetail(error) },
        });
        return;
      }
      if (pairing) {
        // The QR's key is the verified one. A different key on the wire is refused, not offered.
        if (!sameBytes(probe.blob, pairing.hostKeyBlob)) {
          publish({ phase: { kind: "edit" }, error: { kind: "hostKeyMismatch" } });
          return;
        }
        if (probe.pin !== "match") {
          try {
            await deps.trustHostKey(parsed.address, probe.blob);
          } catch (error) {
            publish({
              phase: { kind: "edit" },
              error: { kind: "connectFailed", detail: errorDetail(error) },
            });
            return;
          }
        }
        await connect(text);
        return;
      }
      if (probe.pin === "match") {
        await connect(text);
        return;
      }
      pending = { address: parsed.address, text, blob: probe.blob };
      publish({
        phase: {
          kind: "confirm",
          keyType: probe.keyType,
          fingerprint: probe.fingerprint,
          mismatch: probe.pin === "mismatch",
        },
      });
    },
    async trustHostKey() {
      if (state.phase.kind !== "confirm" || !pending) return;
      const target = pending;
      pending = null;
      try {
        await deps.trustHostKey(target.address, target.blob);
      } catch (error) {
        publish({
          phase: { kind: "edit" },
          error: { kind: "connectFailed", detail: errorDetail(error) },
        });
        return;
      }
      await connect(target.text);
    },
    rejectHostKey() {
      if (state.phase.kind !== "confirm") return;
      pending = null;
      publish({ phase: { kind: "edit" } });
    },
    close() {
      closed = true;
      pending = null;
      listeners.clear();
    },
  };
}
