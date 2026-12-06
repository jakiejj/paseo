import { mkdir, readFile, rename, writeFile } from "node:fs/promises";
import path from "node:path";
import { z } from "zod";

// Secrets the renderer hands to the main process (cluster client tokens). Each value is encrypted
// with Electron `safeStorage` (Keychain on macOS, DPAPI on Windows, Secret Service/kwallet on
// Linux) and the ciphertexts sit in one JSON file under userData, so the renderer's localStorage
// never holds them. The cipher is injected so tests run without Electron.

export interface SecretCipher {
  isAvailable(): boolean;
  encrypt(plain: string): Buffer;
  decrypt(cipher: Buffer): string;
}

const SecretFileSchema = z.strictObject({
  version: z.literal(1),
  secrets: z.record(z.string(), z.string()),
});

export interface SecretStore {
  get(key: string): Promise<string | null>;
  set(key: string, value: string): Promise<void>;
  delete(key: string): Promise<void>;
}

export function createSecretStore(input: { filePath: string; cipher: SecretCipher }): SecretStore {
  const { filePath, cipher } = input;
  let tail: Promise<unknown> = Promise.resolve();

  // Reads and writes run one at a time, so a write never lands under an earlier one.
  function serial<T>(work: () => Promise<T>): Promise<T> {
    const next = tail.then(work, work);
    tail = next.catch(() => undefined);
    return next;
  }

  async function load(): Promise<Record<string, string>> {
    let text: string;
    try {
      text = await readFile(filePath, "utf8");
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === "ENOENT") return {};
      throw error;
    }
    const parsed = SecretFileSchema.safeParse(JSON.parse(text));
    return parsed.success ? { ...parsed.data.secrets } : {};
  }

  async function save(secrets: Record<string, string>): Promise<void> {
    await mkdir(path.dirname(filePath), { recursive: true });
    const tmp = `${filePath}.${process.pid}.tmp`;
    await writeFile(tmp, JSON.stringify({ version: 1, secrets }), { mode: 0o600 });
    await rename(tmp, filePath);
  }

  function requireCipher(): void {
    if (!cipher.isAvailable()) throw new Error("OS encryption (safeStorage) is unavailable");
  }

  return {
    get: (key) =>
      serial(async () => {
        const stored = (await load())[key];
        if (stored === undefined) return null;
        requireCipher();
        return cipher.decrypt(Buffer.from(stored, "base64"));
      }),
    set: (key, value) =>
      serial(async () => {
        requireCipher();
        const secrets = await load();
        secrets[key] = cipher.encrypt(value).toString("base64");
        await save(secrets);
      }),
    delete: (key) =>
      serial(async () => {
        const secrets = await load();
        if (!(key in secrets)) return;
        delete secrets[key];
        await save(secrets);
      }),
  };
}

function requireString(value: unknown, name: string): string {
  if (typeof value !== "string") throw new Error(`${name} must be a string`);
  return value;
}

export function registerSecretStoreHandlers(input: {
  store: SecretStore;
  handle: (channel: string, listener: (event: unknown, ...args: unknown[]) => unknown) => void;
}): void {
  const { store, handle } = input;
  handle("paseo:secrets:get", (_event, key) => store.get(requireString(key, "key")));
  handle("paseo:secrets:set", (_event, key, value) =>
    store.set(requireString(key, "key"), requireString(value, "value")),
  );
  handle("paseo:secrets:delete", (_event, key) => store.delete(requireString(key, "key")));
}
