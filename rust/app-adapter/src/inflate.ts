// Frame decompression (DESIGN.md D1). The adapter always offers raw deflate: fflate is
// pure JS, so it runs the same on Hermes, the browser and Electron. A native app can
// register a zstd decoder (registerZstdDecoder); zstd is offered first only then, and the
// daemon picks zstd whenever it is offered.
//
// The daemon keeps one compression stream per channel and flushes it at every frame,
// so each channel needs its own long-lived decoder. A channel's stream starts over
// when the daemon gives the channel to a new subscription, so reset the decoder when
// a subscription maps the channel and drop it when the subscription ends.

import { Inflate } from "fflate";

export const DEFLATE = "deflate";
export const ZSTD = "zstd";

/** One channel's streaming decoder. zstd frames may end and a new one follow on the same stream. */
export interface StreamDecoder {
  /** Decode one frame's payload. Throws on corrupt data. */
  push(payload: Uint8Array): Uint8Array;
  /** Release native resources; the decoder is not used again. */
  free(): void;
}

export type StreamDecoderFactory = () => StreamDecoder;

let zstdDecoderFactory: StreamDecoderFactory | null = null;

/** Install (or with null, remove) the zstd decoder; affects connections opened afterwards. */
export function registerZstdDecoder(factory: StreamDecoderFactory | null): void {
  zstdDecoderFactory = factory;
}

/** Codecs offered in `hello`, in preference order. */
const IPV4_LOOPBACK = /^127(?:\.(?:25[0-5]|2[0-4]\d|1?\d?\d)){3}$/;

/** True when a daemon URL never leaves this machine: a loopback host or a Unix socket. */
export function isLocalDaemonUrl(url: string): boolean {
  let parsed: URL;
  try {
    parsed = new URL(url);
  } catch {
    return false;
  }
  if (parsed.protocol === "ws+unix:") return true;
  const host = parsed.hostname.toLowerCase().replace(/^\[|\]$/g, "");
  return (
    host === "localhost" ||
    host.endsWith(".localhost") ||
    host === "::1" ||
    IPV4_LOOPBACK.test(host)
  );
}

export function offeredCodecs(): string[] {
  return zstdDecoderFactory ? [ZSTD, DEFLATE] : [DEFLATE];
}

/** Codecs offered when no zstd decoder is registered. */
export const OFFERED_CODECS: readonly string[] = [DEFLATE];

const EMPTY = new Uint8Array(0);

function deflateDecoder(): StreamDecoder {
  const inflate = new Inflate();
  // fflate calls `ondata` once per push, with a copy.
  let out: Uint8Array = EMPTY;
  inflate.ondata = (chunk) => {
    out = chunk;
  };
  return {
    push(payload) {
      out = EMPTY;
      inflate.push(payload, false);
      return out;
    },
    free() {},
  };
}

/** The decoder factory for a codec the daemon chose, or null when this client cannot decode it. */
export function decoderFactoryFor(codec: string): StreamDecoderFactory | null {
  if (codec === DEFLATE) return deflateDecoder;
  if (codec === ZSTD) return zstdDecoderFactory;
  return null;
}

export class ChannelInflaters {
  private readonly streams = new Map<number, StreamDecoder>();

  constructor(private readonly factory: StreamDecoderFactory = deflateDecoder) {}

  /** Decode one frame's payload on `channel`. Throws on corrupt data. */
  decode(channel: number, payload: Uint8Array): Uint8Array {
    let s = this.streams.get(channel);
    if (!s) {
      s = this.factory();
      this.streams.set(channel, s);
    }
    return s.push(payload);
  }

  /** Forget `channel`'s stream; its next frame starts a new one. */
  reset(channel: number): void {
    this.streams.get(channel)?.free();
    this.streams.delete(channel);
  }

  /** Free every stream. */
  dispose(): void {
    for (const s of this.streams.values()) s.free();
    this.streams.clear();
  }

  get size(): number {
    return this.streams.size;
  }
}
