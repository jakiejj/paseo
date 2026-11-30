// Frame decompression (DESIGN.md D1). The adapter offers raw deflate only: fflate is
// pure JS, so it runs the same on Hermes, the browser and Electron, and the daemon
// picks deflate when zstd is not offered.
//
// The daemon keeps one deflate stream per channel and sync-flushes it at every frame,
// so each channel needs its own long-lived decoder. A channel's stream starts over
// when the daemon gives the channel to a new subscription, so reset the decoder when
// a subscription maps the channel and drop it when the subscription ends.

import { Inflate } from "fflate";

export const DEFLATE = "deflate";

/** Codecs offered in `hello`, in preference order. */
export const OFFERED_CODECS: readonly string[] = [DEFLATE];

interface Stream {
  inflate: Inflate;
  /** What the last push produced: fflate calls `ondata` once per push, with a copy. */
  out: Uint8Array;
}

const EMPTY = new Uint8Array(0);

export class ChannelInflaters {
  private readonly streams = new Map<number, Stream>();

  /** Inflate one frame's payload on `channel`. Throws on corrupt data. */
  decode(channel: number, payload: Uint8Array): Uint8Array {
    let s = this.streams.get(channel);
    if (!s) {
      const stream: Stream = { inflate: new Inflate(), out: EMPTY };
      stream.inflate.ondata = (chunk) => {
        stream.out = chunk;
      };
      s = stream;
      this.streams.set(channel, s);
    }
    s.out = EMPTY;
    s.inflate.push(payload, false);
    return s.out;
  }

  /** Forget `channel`'s stream; its next frame starts a new one. */
  reset(channel: number): void {
    this.streams.delete(channel);
  }

  get size(): number {
    return this.streams.size;
  }
}
