import type {
  DaemonTransport,
  DaemonTransportFactory,
} from "@getpaseo/client/internal/daemon-client";
import type { RemoteEtHostConnection } from "@/types/host-connection";
import { decodeBase64ToBytes, encodeBinaryToBase64 } from "@/utils/base64-bytes";
import { getNativeEtModule } from "./native-et-module";

export const NATIVE_ET_WEBSOCKET_URL = "ws://native-et/ws";

type NativeEtEvent = { id: string } & (
  | { type: "open" | "close" }
  | { type: "message"; data: string; isBinary: boolean }
  | { type: "error"; message: string }
);

interface NativeEtRequest {
  host: string;
  username: string;
  sshPort: number;
  etPort: number;
  daemonPort: number;
  sshKeyId: string;
  hostKey: string;
  headers?: Record<string, string>;
  protocols?: string[];
}

export interface NativeEtModule {
  isAvailable(): boolean;
  pickAndImportIdentity(): Promise<string | null>;
  deleteIdentity(sshKeyId: string): Promise<void>;
  storeDaemonPassword(sshKeyId: string, password: string): Promise<void>;
  connect(id: string, request: NativeEtRequest): Promise<void>;
  send(id: string, data: string, isBinary: boolean): Promise<void>;
  close(id: string): Promise<void>;
  addListener(
    name: "onConnectionEvent",
    listener: (event: NativeEtEvent) => void,
  ): { remove(): void };
}

export function isNativeEtAvailable(): boolean {
  return getNativeEtModule() !== null;
}

export function pickNativeEtIdentity(): Promise<string | null> {
  const module = getNativeEtModule();
  if (!module) return Promise.reject(new Error("Native Eternal Terminal is unavailable"));
  return module.pickAndImportIdentity();
}

export function deleteNativeEtIdentity(sshKeyId: string): Promise<void> {
  return getNativeEtModule()?.deleteIdentity(sshKeyId) ?? Promise.resolve();
}

export function storeNativeEtPassword(sshKeyId: string, password: string): Promise<void> {
  const module = getNativeEtModule();
  if (!module) return Promise.reject(new Error("Native Eternal Terminal is unavailable"));
  return module.storeDaemonPassword(sshKeyId, password);
}

export function createNativeEtTransportFactory(
  connection: RemoteEtHostConnection,
  native: NativeEtModule | null = getNativeEtModule(),
): DaemonTransportFactory {
  const identity = connection.nativeIdentity;
  if (!native || !identity) {
    throw new Error("This Eternal Terminal connection requires the iOS transport and its SSH key");
  }
  const separator = connection.host.lastIndexOf("@");
  const username = connection.host.slice(0, separator);
  const host = connection.host.slice(separator + 1);
  if (separator <= 0 || !host) {
    throw new Error("The Eternal Terminal target requires an explicit SSH username");
  }

  return ({ headers, protocols }) => {
    const id = globalThis.crypto.randomUUID();
    const openHandlers = new Set<() => void>();
    const closeHandlers = new Set<(event?: unknown) => void>();
    const errorHandlers = new Set<(event?: unknown) => void>();
    const messageHandlers = new Set<(data: unknown, isBinary: boolean) => void | Promise<void>>();
    let state: "connecting" | "open" | "closed" = "connecting";
    let writeTail = Promise.resolve();

    const close = (event?: unknown, error?: Error) => {
      if (state === "closed") return;
      state = "closed";
      subscription.remove();
      void native.close(id).catch(() => undefined);
      if (error) {
        for (const handler of errorHandlers) handler(error);
      }
      for (const handler of closeHandlers) handler(event);
    };
    const fail = (message: string) => close(undefined, new Error(message));

    const subscription = native.addListener("onConnectionEvent", (event) => {
      if (event.id !== id || state === "closed") return;
      if (event.type === "open") {
        if (state !== "connecting") return;
        state = "open";
        for (const handler of openHandlers) handler();
      } else if (event.type === "message" && state === "open") {
        try {
          const data = event.isBinary ? decodeBase64ToBytes(event.data) : event.data;
          for (const handler of messageHandlers) {
            void Promise.resolve(handler(data, event.isBinary)).catch(() =>
              fail("Could not deliver Eternal Terminal data"),
            );
          }
        } catch {
          fail("Could not decode Eternal Terminal data");
        }
      } else if (event.type === "close") {
        close();
      } else if (event.type === "error") {
        fail(event.message);
      }
    });

    queueMicrotask(() => {
      if (state === "closed") return;
      void native
        .connect(id, {
          host,
          username,
          sshPort: connection.sshPort ?? 22,
          etPort: connection.etPort,
          daemonPort: connection.daemonPort,
          ...identity,
          ...(headers ? { headers } : {}),
          ...(protocols ? { protocols } : {}),
        })
        .catch(() => fail("Could not open the iOS Eternal Terminal connection"));
    });

    const transport: DaemonTransport = {
      supportsDrain: false,
      maxFrameBytes: 16 * 1024 * 1024,
      send: (data) => {
        writeTail = writeTail
          .then(() => {
            if (state !== "open") return;
            const isBinary = typeof data !== "string";
            return native.send(id, isBinary ? encodeBinaryToBase64(data) : data, isBinary);
          })
          .catch(() => fail("Could not send Eternal Terminal data"));
        return writeTail;
      },
      close: (code, reason) => close({ code, reason }),
      onMessage: (handler) => {
        messageHandlers.add(handler);
        return () => messageHandlers.delete(handler);
      },
      onOpen: (handler) => {
        openHandlers.add(handler);
        return () => openHandlers.delete(handler);
      },
      onClose: (handler) => {
        closeHandlers.add(handler);
        return () => closeHandlers.delete(handler);
      },
      onError: (handler) => {
        errorHandlers.add(handler);
        return () => errorHandlers.delete(handler);
      },
    };
    return transport;
  };
}
