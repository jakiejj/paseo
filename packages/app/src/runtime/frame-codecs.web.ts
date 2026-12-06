import type { FrameCodec } from "@getpaseo/protocol/frame-transport";
import { createWebDeflateRawCodec } from "@getpaseo/protocol/web-frame-codec";

let cached: readonly FrameCodec[] | null = null;

/** Browser / Electron host codecs via native Web CompressionStream("deflate-raw"). */
function createAppFrameCodecs(): readonly FrameCodec[] {
  if (cached !== null) return cached;
  const deflate = createWebDeflateRawCodec();
  cached = deflate ? [deflate] : [];
  return cached;
}

export function appFrameCodecConfig(): { frameCodecs: readonly FrameCodec[] } {
  return { frameCodecs: createAppFrameCodecs() };
}
