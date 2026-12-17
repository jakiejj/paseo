import { lanService, service, suffix } from "./lan-address";
import { isRustDaemonAdapterBuild } from "./adapter-build";
import { getEtNative, nativeByteStream, type PaseoEtTunnelNative } from "./et/native";
import { createEtTransportFactory } from "./et/et-transport";
import type { ByteStream } from "./et/byte-stream";

interface LanNative extends PaseoEtTunnelNative {
  openAuthenticatedLan?(name: string): Promise<number>;
  openPairedLan?(name: string): Promise<number>;
  browseLan(): Promise<string[]>;
  openLan(name: string): Promise<{ id: number; code: string }>;
}
function native(): LanNative | null {
  if (!isRustDaemonAdapterBuild) return null;
  const module = getEtNative();
  return module && "browseLan" in module && "openLan" in module ? (module as LanNative) : null;
}
export function hasLan() {
  return native() !== null;
}
const key = (name: string) => "lan." + name.slice(-32);
export async function nearbyMacs() {
  const module = native();
  if (!module) throw new Error("LAN discovery requires Paseo RS on iPhone.");
  return (await module.browseLan()).filter((name) => service.test(name));
}

async function exchange(stream: ByteStream, request: string, timeout: number) {
  const deadline = setTimeout(() => stream.close(), timeout);
  try {
    await stream.write(new TextEncoder().encode(request + "\n"));
    let text = "";
    while (text.length < 100) {
      const bytes = await stream.read(100);
      if (!bytes) break;
      text += new TextDecoder().decode(bytes);
      if (text.endsWith("\n")) return text.slice(0, -1);
    }
    throw new Error("The Mac closed the connection. Check LAN access or pair again.");
  } finally {
    clearTimeout(deadline);
  }
}

export async function pairMac(
  name: string,
  showCode: (code: string) => void,
  confirm: (code: string) => Promise<boolean>,
) {
  const module = native();
  if (!module || !service.test(name)) throw new Error("Invalid Mac");
  const { id, code } = await module.openLan(name);
  const stream = nativeByteStream(module, id);
  try {
    showCode(code);
    const token = await exchange(stream, "PAIR", 90000);
    if (!/^psk_[0-9a-f]{48}$/.test(token)) throw new Error("Pairing refused.");
    if (!(await confirm(code))) throw new Error("Pairing cancelled.");
    await module.secretSet(key(name), token);
    return name + suffix;
  } finally {
    stream.close();
  }
}

export function lanClientConfig(endpoint: string) {
  const name = lanService(endpoint);
  if (!name) return null;
  const module = native();
  if (!module) throw new Error("This build cannot open a paired LAN connection.");
  const loadToken = () => module.secretGet(key(name));
  const missing = () => {
    throw new Error("Pair this iPhone with the Mac again.");
  };
  return {
    url: "ws://127.0.0.1/ws",
    password: undefined,
    localCredential: undefined,
    connectTimeoutMs: 15000,
    transportFactory: createEtTransportFactory({
      loadToken,
      issueToken: async () => missing(),
      forgetToken: () => module.secretDelete(key(name)),
      async openStream() {
        if (module.openAuthenticatedLan) {
          return nativeByteStream(module, await module.openAuthenticatedLan(name));
        }
        const token = await loadToken();
        if (!token) return missing();
        const id = module.openPairedLan
          ? await module.openPairedLan(name)
          : (await module.openLan(name)).id;
        const stream = nativeByteStream(module, id);
        try {
          if ((await exchange(stream, "OPEN " + token, 7000)) !== "OK") return missing();
          return stream;
        } catch (error) {
          stream.close();
          throw error;
        }
      },
    }),
  };
}
