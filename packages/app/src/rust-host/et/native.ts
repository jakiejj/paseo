// Bindings to the paseo-et-tunnel native module (packages/app/modules/paseo-et-tunnel). Absent on
// web and in builds without the module; ET also needs the vendored SDK (`etAvailable()`), while
// zstd, secrets, key generation and plain TCP work without it.

import { requireOptionalNativeModule } from "expo-modules-core";
import type { ByteStream } from "./byte-stream";

export interface NativeTunnelOptions {
  host: string;
  sshPort: number;
  etPort: number;
  user: string;
  privateKey: string;
  passphrase: string | null;
  /** Pinned host key blob, base64. */
  hostKeyB64: string;
  targetPort: number;
  timeoutMs: number;
}

export interface NativeSshExecOptions {
  host: string;
  sshPort: number;
  user: string;
  privateKey: string;
  passphrase: string | null;
  hostKeyB64: string;
  command: string;
  timeoutMs: number;
}

export interface PaseoEtTunnelNative {
  etAvailable(): boolean;
  zstdCreate(): number;
  zstdDecompress(handle: number, input: Uint8Array): Uint8Array;
  zstdFree(handle: number): void;
  close(stream: number): void;
  pathChanged(stream: number): void;
  generateEd25519(): { seed: Uint8Array; publicKey: Uint8Array };
  openTcp(host: string, port: number, timeoutMs: number): Promise<number>;
  openTunnel(options: NativeTunnelOptions): Promise<number>;
  read(stream: number, maxBytes: number): Promise<Uint8Array | null>;
  write(stream: number, data: Uint8Array): Promise<void>;
  sshExec(options: NativeSshExecOptions): Promise<{ exitStatus: number; stdout: string }>;
  secretGet(key: string): Promise<string | null>;
  secretSet(key: string, value: string): Promise<void>;
  secretDelete(key: string): Promise<void>;
}

/** Error codes the module rejects with. */
export type EtNativeErrorCode =
  | "ERR_ET_INVALID_ARGUMENT"
  | "ERR_ET_CONNECT_FAILED"
  | "ERR_ET_AUTH_FAILED"
  | "ERR_ET_TARGET_REFUSED"
  | "ERR_ET_TIMEOUT"
  | "ERR_ET_SESSION_LOST"
  | "ERR_ET_CLOSED"
  | "ERR_ET_IO"
  | "ERR_ET_BUSY"
  | "ERR_ET_LIMIT_EXCEEDED"
  | "ERR_ET_UNAVAILABLE"
  | "ERR_SSH_HOST_KEY_MISMATCH"
  | "ERR_SSH_AUTH_FAILED"
  | "ERR_TCP"
  | "ERR_ZSTD"
  | "ERR_SECRET";

const nativeModule = requireOptionalNativeModule<PaseoEtTunnelNative>("PaseoEtTunnel");

export function getEtNative(): PaseoEtTunnelNative | null {
  return nativeModule;
}

/** True when this build can open ET tunnels. */
export function isEtTunnelSupported(): boolean {
  try {
    return nativeModule?.etAvailable() === true;
  } catch {
    return false;
  }
}

export function requireEtNative(): PaseoEtTunnelNative {
  if (!nativeModule) throw new Error("This build cannot open et:// connections");
  return nativeModule;
}

export function nativeErrorCode(error: unknown): string | null {
  if (error && typeof error === "object" && "code" in error) {
    const code = (error as { code: unknown }).code;
    return typeof code === "string" ? code : null;
  }
  return null;
}

/** A ByteStream over a native stream id (tunnel or TCP). `close` is idempotent. */
export function nativeByteStream(
  native: PaseoEtTunnelNative,
  id: number,
): ByteStream & {
  pathChanged(): void;
} {
  let closed = false;
  return {
    read: (maxBytes) => native.read(id, maxBytes),
    write: (data) => native.write(id, data),
    close: () => {
      if (closed) return;
      closed = true;
      try {
        native.close(id);
      } catch {
        // Already closed natively.
      }
    },
    pathChanged: () => {
      if (!closed) native.pathChanged(id);
    },
  };
}
