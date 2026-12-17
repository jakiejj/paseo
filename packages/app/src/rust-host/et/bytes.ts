// Byte helpers shared by the ET pieces: base64 without depending on atob/btoa (Hermes builds
// differ) and SSH wire encoding (RFC 4251 §5).

export { base64Encode, base64Decode } from "../../../../../rust/app-adapter/src/base64";

export function concatBytes(parts: readonly Uint8Array[]): Uint8Array {
  let total = 0;
  for (const p of parts) total += p.length;
  const out = new Uint8Array(total);
  let o = 0;
  for (const p of parts) {
    out.set(p, o);
    o += p.length;
  }
  return out;
}

export function bytesEqual(a: Uint8Array, b: Uint8Array): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) if (a[i] !== b[i]) return false;
  return true;
}

const encoder = new TextEncoder();
const decoder = new TextDecoder();

export function utf8(text: string): Uint8Array {
  return encoder.encode(text);
}

export function fromUtf8(bytes: Uint8Array): string {
  return decoder.decode(bytes);
}

export function sshUint32(value: number): Uint8Array {
  const out = new Uint8Array(4);
  new DataView(out.buffer).setUint32(0, value >>> 0);
  return out;
}

export function sshString(value: Uint8Array | string): Uint8Array {
  const bytes = typeof value === "string" ? utf8(value) : value;
  return concatBytes([sshUint32(bytes.length), bytes]);
}

/** Sequential reader over SSH wire data; every read throws past the end. */
export class SshReader {
  private offset = 0;

  constructor(private readonly bytes: Uint8Array) {}

  get remaining(): number {
    return this.bytes.length - this.offset;
  }

  byte(): number {
    if (this.remaining < 1) throw new Error("Truncated SSH data");
    return this.bytes[this.offset++];
  }

  uint32(): number {
    if (this.remaining < 4) throw new Error("Truncated SSH data");
    const v = new DataView(this.bytes.buffer, this.bytes.byteOffset + this.offset, 4).getUint32(0);
    this.offset += 4;
    return v;
  }

  raw(length: number): Uint8Array {
    if (length < 0 || this.remaining < length) throw new Error("Truncated SSH data");
    const out = this.bytes.subarray(this.offset, this.offset + length);
    this.offset += length;
    return out;
  }

  string(): Uint8Array {
    return this.raw(this.uint32());
  }

  text(): string {
    return fromUtf8(this.string());
  }

  nameList(): string[] {
    const text = this.text();
    return text === "" ? [] : text.split(",");
  }
}
