// A duplex byte stream: an ET tunnel or a plain TCP socket from the native module, or a Node
// socket in tests. At most one read and one write are in flight at a time.

import { concatBytes } from "./bytes";

export interface ByteStream {
  /** Up to `maxBytes`; null at end of stream. */
  read(maxBytes: number): Promise<Uint8Array | null>;
  write(data: Uint8Array): Promise<void>;
  close(): void;
}

export const READ_CHUNK = 64 * 1024;

/** Reads exact lengths and lines over a ByteStream, keeping what it over-read. */
export class BufferedReader {
  private buffer: Uint8Array = new Uint8Array(0);

  constructor(private readonly stream: ByteStream) {}

  /** Bytes read past the last consumed position; hand them to the next owner of the stream. */
  takeBuffered(): Uint8Array {
    const out = this.buffer;
    this.buffer = new Uint8Array(0);
    return out;
  }

  private async fill(): Promise<void> {
    const chunk = await this.stream.read(READ_CHUNK);
    if (chunk === null) throw new Error("Connection closed");
    this.buffer = this.buffer.length === 0 ? chunk : concatBytes([this.buffer, chunk]);
  }

  async exact(length: number): Promise<Uint8Array> {
    while (this.buffer.length < length) await this.fill();
    const out = this.buffer.slice(0, length);
    this.buffer = this.buffer.subarray(length);
    return out;
  }

  /** Bytes up to and including `delimiter`, at most `limit` bytes. */
  async until(delimiter: Uint8Array, limit: number): Promise<Uint8Array> {
    for (;;) {
      const at = indexOf(this.buffer, delimiter);
      if (at >= 0) return this.exact(at + delimiter.length);
      if (this.buffer.length >= limit) throw new Error("Line too long");
      await this.fill();
    }
  }
}

function indexOf(haystack: Uint8Array, needle: Uint8Array): number {
  outer: for (let i = 0; i + needle.length <= haystack.length; i++) {
    for (let j = 0; j < needle.length; j++) if (haystack[i + j] !== needle[j]) continue outer;
    return i;
  }
  return -1;
}
