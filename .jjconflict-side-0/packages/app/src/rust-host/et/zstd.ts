import * as PaseoClient from "@getpaseo/client";
import { getEtNative } from "./native";

// Registers the native zstd decoder with the Rust adapter, so `hello` offers zstd ahead of
// deflate. Web and builds without paseo-et-tunnel keep deflate only. The real @getpaseo/client
// has no registerZstdDecoder, so it is found by name like the adapter's build marker.

interface ZstdDecoder {
  push(payload: Uint8Array): Uint8Array;
  free(): void;
}

let installed = false;

export function installNativeZstd(): boolean {
  if (installed) return true;
  const native = getEtNative();
  const register: unknown = Reflect.get(PaseoClient, "registerZstdDecoder");
  if (!native || typeof register !== "function") return false;
  register((): ZstdDecoder => {
    const handle = native.zstdCreate();
    let freed = false;
    return {
      push: (payload) => native.zstdDecompress(handle, payload),
      free: () => {
        if (freed) return;
        freed = true;
        native.zstdFree(handle);
      },
    };
  });
  installed = true;
  return true;
}
