import { createStore, type StoreApi } from "zustand/vanilla";
import { parseEtTransportUri } from "@getpaseo/protocol/et-transport";
import { parseSshTransportUri } from "@getpaseo/protocol/ssh-transport";
import { normalizeNativeEtIdentity } from "@/types/host-connection";
import type { NativeEtIdentity } from "@/types/host-connection";
import type { DaemonHelloRejection } from "@getpaseo/client/internal/daemon-client";
import {
  DaemonConnectionTestError,
  getConnectionHelloRejection,
} from "@/utils/test-daemon-connection";
import type { LinkPairing } from "@/runtime/host-runtime";
import { type EtPairing, isEtPairingLink, parseEtPairingLink } from "./et-pairing";
import { openPairLink, type PairLink } from "./pair-link-model";
import { pairingLinkFromScan } from "./scan-link";

export type RemoteHostMethod = "ssh" | "et";
/** `etTunnel` is the Rust daemon over the native ET tunnel; `et` is Remote ET. */
export type AddHostMethod = "direct" | RemoteHostMethod | "etTunnel" | "link" | "scan";

export function parseRemoteHostInput(method: RemoteHostMethod, address: string, password: string) {
  const target = address.trim();
  const credential = password === "" ? undefined : password;
  if (method === "et") {
    return { method, target: { ...parseEtTransportUri(target), password: credential } };
  }
  return { method, target: { ...parseSshTransportUri(target), password: credential } };
}
export function parseNativeEtIdentity(host: string, sshKeyId: string | null, hostKey: string) {
  return normalizeNativeEtIdentity(host, { sshKeyId: sshKeyId ?? "", hostKey });
}

type TargetError =
  | { type: "targetRequired" | "invalidTarget" | "usernameRequired" | "unableToSave" }
  | { type: "failedToConnect"; detail: string }
  | { type: "refused"; rejection: DaemonHelloRejection; hostName: string };

interface RemoteHostFormState {
  status: "idle" | "picking" | "saving";
  hasSshKey: boolean;
  targetError: TargetError | null;
  identityError: "identityRequired" | "importFailed" | null;
  hostKeyError: "invalidHostKey" | null;
}

export function openRemoteHostForm(options: {
  method: RemoteHostMethod;
  nativeEt: boolean;
  pickIdentity: () => Promise<string | null>;
  deleteIdentity: (id: string) => Promise<void>;
}) {
  const store = createStore<RemoteHostFormState>(() => ({
    status: "idle",
    hasSshKey: false,
    targetError: null,
    identityError: null,
    hostKeyError: null,
  }));
  let mounted = false;
  let target = "";
  let password = "";
  let hostKey = "";
  let sshKeyId: string | null = null;

  function deleteIdentity(id: string) {
    void options.deleteIdentity(id).catch(() => undefined);
  }

  function releaseIdentity() {
    if (sshKeyId) deleteIdentity(sshKeyId);
    sshKeyId = null;
  }

  return {
    store,
    mount() {
      mounted = true;
    },
    close() {
      mounted = false;
      target = "";
      password = "";
      hostKey = "";
      if (store.getState().status !== "saving") releaseIdentity();
    },
    isBusy() {
      return store.getState().status !== "idle";
    },
    setTarget(value: string) {
      target = value;
    },
    setPassword(value: string) {
      password = value;
    },
    setHostKey(value: string) {
      hostKey = value;
    },
    async chooseIdentity() {
      if (!mounted || !options.nativeEt || store.getState().status !== "idle") return;
      store.setState({ status: "picking", identityError: null });
      try {
        const id = await options.pickIdentity();
        if (!id) return;
        if (!mounted) {
          deleteIdentity(id);
          return;
        }
        releaseIdentity();
        sshKeyId = id;
        store.setState({ hasSshKey: true });
      } catch {
        if (mounted) store.setState({ identityError: "importFailed" });
      } finally {
        store.setState({ status: "idle" });
      }
    },
    async submit<T>(
      save: (
        input: ReturnType<typeof parseRemoteHostInput>,
        nativeIdentity: NativeEtIdentity | undefined,
      ) => Promise<T>,
    ): Promise<T | null> {
      if (!mounted || store.getState().status !== "idle") return null;
      store.setState({ targetError: null, identityError: null, hostKeyError: null });
      if (!target.trim()) {
        store.setState({ targetError: { type: "targetRequired" } });
        return null;
      }
      let input: ReturnType<typeof parseRemoteHostInput>;
      try {
        input = parseRemoteHostInput(options.method, target, password);
      } catch {
        store.setState({ targetError: { type: "invalidTarget" } });
        return null;
      }
      let nativeIdentity: NativeEtIdentity | undefined;
      if (options.nativeEt && input.method === "et") {
        if (input.target.host.indexOf("@") <= 0) {
          store.setState({ targetError: { type: "usernameRequired" } });
          return null;
        }
        if (!sshKeyId) {
          store.setState({ identityError: "identityRequired" });
          return null;
        }
        try {
          nativeIdentity = parseNativeEtIdentity(input.target.host, sshKeyId, hostKey);
        } catch {
          store.setState({ hostKeyError: "invalidHostKey" });
          return null;
        }
      }
      store.setState({ status: "saving" });
      try {
        const result = await save(input, nativeIdentity);
        sshKeyId = null;
        password = "";
        return mounted ? result : null;
      } catch (error) {
        if (mounted) {
          const rejection = getConnectionHelloRejection(error);
          let targetError: TargetError;
          if (rejection) {
            targetError = { type: "refused", rejection, hostName: input.target.host };
          } else if (error instanceof DaemonConnectionTestError) {
            targetError = { type: "failedToConnect", detail: error.message };
          } else {
            targetError = { type: "unableToSave" };
          }
          store.setState({ targetError });
        } else {
          releaseIdentity();
        }
        return null;
      } finally {
        store.setState({ status: "idle" });
      }
    },
  };
}

/**
 * Which methods the list offers. `"manual"` is the ones the user types or pastes, for a surface
 * that already offers the QR scanner beside it.
 */
export type AddHostMenu = "all" | "manual";

/** The methods that depend on where the app runs. Direct connections and links work everywhere. */
export interface AddHostCapabilities {
  scan: boolean;
  ssh: boolean;
  // FORK(host-routes): Eternal Terminal, and saving access to a cluster.
  /** Remote ET, through the desktop or native client. */
  et?: boolean;
  /** The Rust daemon over the native ET tunnel. */
  etTunnel?: boolean;
  cluster?: boolean;
}

export function addHostMenuMethods(
  menu: AddHostMenu,
  capabilities: AddHostCapabilities,
): AddHostMethod[] {
  const methods: AddHostMethod[] = ["direct"];
  if (menu === "all" && capabilities.ssh) methods.push("ssh");
  if (capabilities.et) methods.push("et");
  if (capabilities.etTunnel) methods.push("etTunnel");
  if (menu === "all" && capabilities.scan) methods.push("scan");
  methods.push("link");
  return methods;
}

export interface AddHostOptions {
  expectedServerId?: string;
  /** Opens this method. Without one the flow opens on the list of methods. */
  method?: AddHostMethod;
  /** A link the app was opened with. The session starts on the pairing sheet, already pairing it. */
  openedLink?: string;
  /** The list the flow opens on and returns to. Defaults to every method. */
  menu?: AddHostMenu;
  onAdded?: (serverId: string) => void;
  onDismiss?: () => void;
  /** Fills in the ET tunnel step's address (Add cluster given an et:// address). */
  etAddress?: string;
}

/** Where the session is: the method list, or one method's sheet. */
export type AddHostStep =
  | { method: "link"; pairLink: PairLink }
  | { method: Exclude<AddHostMethod, "link"> | null };

export interface AddHostSession {
  expectedServerId?: string;
  id: number;
  etAddress: string | null;
  /** A `paseo-et` QR code, once scanned: the ET step prefills from it and pins its host key. */
  etPairing: EtPairing | null;
  menu: AddHostMenu;
  step: StoreApi<AddHostStep>;
  choose(method: AddHostMethod | null): void;
  /**
   * Takes what the camera read. A pairing link moves a scanning session to the pairing sheet;
   * any other code, or a later frame of the same one, does nothing.
   */
  scan(data: string): void;
  /** Leaves a method for the list. An opened link came from no list, so this closes. */
  back(): void;
  close(): void;
  complete(result: { serverId: string }): void;
  pairEt(pairing: EtPairing): void;
  /**
   * Runs one pairing attempt. Its signal aborts when the session starts another attempt, closes,
   * completes or is replaced. A session that is over hands out an aborted signal.
   */
  attempt<T>(run: (signal: AbortSignal) => Promise<T>): Promise<T>;
}

export function createAddHostFlow(deps: {
  beginLinkPairing: (expectedServerId?: string) => LinkPairing;
}) {
  const store = createStore<{ session: AddHostSession | null }>(() => ({ session: null }));
  let nextId = 0;
  function createSession(options: AddHostOptions) {
    const { openedLink } = options;
    const step = createStore<AddHostStep>(() => ({ method: null }));
    let running: AbortController | null = null;
    let ended = false;
    const session: AddHostSession = {
      id: ++nextId,
      expectedServerId: options.expectedServerId,
      etAddress: options.etAddress ?? null,
      etPairing: null,
      menu: options.menu ?? "all",
      step,
      choose(method: AddHostMethod | null) {
        step.setState(stepFor(method), true);
      },
      scan(data) {
        if (step.getState().method !== "scan") return;
        // FORK(rs-lan-pairing): ET pairing codes, and the direct codes `paseo pair` prints.
        const link = pairingLinkFromScan(data);
        if (!link) return;
        if (isEtPairingLink(link)) {
          const parsed = parseEtPairingLink(link);
          if (parsed.ok) session.pairEt(parsed.pairing);
          else step.setState(rejectedLinkSheet(link, parsed.error), true);
          return;
        }
        step.setState(pairingSheet(link), true);
      },
      back() {
        if (openedLink !== undefined) session.close();
        else session.choose(null);
      },
      pairEt(pairing: EtPairing) {
        session.etPairing = pairing;
        session.etAddress = pairing.address;
        step.setState({ method: "etTunnel" }, true);
      },
      close() {
        if (store.getState().session !== session) return;
        store.setState({ session: null });
        options.onDismiss?.();
      },
      complete({ serverId }: { serverId: string }) {
        if (store.getState().session !== session) return;
        store.setState({ session: null });
        options.onAdded?.(serverId);
      },
      attempt<T>(run: (signal: AbortSignal) => Promise<T>) {
        running?.abort();
        running = new AbortController();
        if (ended) running.abort();
        return run(running.signal);
      },
    };
    function pairingSheet(
      externalLink?: string,
      pairing = deps.beginLinkPairing(options.expectedServerId),
    ): AddHostStep {
      const pairLink = openPairLink({
        pairing,
        attempt: session.attempt,
        externalLink,
        onConnected: (serverId) => session.complete({ serverId }),
        onDeclined: session.back,
      });
      return { method: "link", pairLink };
    }
    /** The pairing sheet explaining a scanned code that names no host to pair with. */
    function rejectedLinkSheet(link: string, reason: string): AddHostStep {
      const pairing = deps.beginLinkPairing(options.expectedServerId);
      return pairingSheet(link, {
        ...pairing,
        submitExternal: async () => ({ status: "failed", error: new Error(reason) }),
      });
    }
    function stepFor(method: AddHostMethod | null): AddHostStep {
      return method === "link" ? pairingSheet() : { method };
    }
    // Every way a session ends takes it out of the store.
    const unsubscribe = store.subscribe((state) => {
      if (state.session === session) return;
      unsubscribe();
      ended = true;
      running?.abort();
    });
    step.setState(openedLink ? pairingSheet(openedLink) : stepFor(options.method ?? null), true);
    return session;
  }
  return {
    store,
    open(options: AddHostOptions = {}) {
      store.setState({ session: createSession(options) });
    },
    /** Ends the session without telling its consumer, for when the flow itself goes away. */
    dispose() {
      store.setState({ session: null });
    },
  };
}
