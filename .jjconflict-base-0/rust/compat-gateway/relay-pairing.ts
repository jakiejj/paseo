import { createHash, randomBytes } from "node:crypto";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import {
  DEFAULT_RELAY_ENDPOINT,
  serializeRelayConnectionUri,
} from "@getpaseo/protocol/daemon-endpoints";
import { loadOrCreateDaemonKeyPair } from "../../packages/server/dist/server/server/daemon-keypair.js";
import {
  ensurePrivateDirectory,
  writePrivateFileAtomicSync,
} from "../../packages/server/dist/server/server/private-files.js";
import { getOrCreateServerId } from "../../packages/server/dist/server/server/server-id.js";

export async function bridgeRelayIdentity(home: string) {
  ensurePrivateDirectory(home);
  const serverId = getOrCreateServerId(home);
  const keys = await loadOrCreateDaemonKeyPair(home);
  return { serverId, ...keys };
}

function credentialPath(home: string, password: string): string {
  return join(home, "phones", createHash("sha256").update(password).digest("hex"));
}

export async function resolvePhoneToken(
  home: string,
  password: string,
): Promise<string | undefined> {
  if (!/^[A-Za-z0-9_-]{43}$/.test(password)) return undefined;
  try {
    return await readFile(credentialPath(home, password), "utf8");
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return undefined;
    throw error;
  }
}

export async function createPhoneLink(home: string, token: string): Promise<string> {
  const { serverId, publicKeyB64 } = await bridgeRelayIdentity(home);
  const password = randomBytes(32).toString("base64url");
  writePrivateFileAtomicSync(credentialPath(home, password), token);
  const uri = serializeRelayConnectionUri({
    offer: {
      v: 2,
      serverId,
      daemonPublicKeyB64: publicKeyB64,
      relay: { endpoint: DEFAULT_RELAY_ENDPOINT, useTls: true },
      minimumSecurityMode: "protected",
    },
    password,
  });
  return `paseo://pair#connect=${encodeURIComponent(uri)}`;
}
