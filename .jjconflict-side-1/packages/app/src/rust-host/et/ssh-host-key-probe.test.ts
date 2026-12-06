import { randomBytes } from "node:crypto";
import { type Server, type Socket, connect, createServer } from "node:net";
import { afterEach, describe, expect, it } from "vitest";
import { BufferedReader } from "./byte-stream";
import { SshReader, concatBytes, sshString, sshUint32, utf8 } from "./bytes";
import { nodeByteStream } from "./node-byte-stream.testutil";
import { LIBSSH2_HOST_KEY_ORDER, encodePacket, probeSshHostKey } from "./ssh-host-key-probe";
import { ed25519PublicKeyBlob } from "./ssh-keys";

const rand = (n: number) => new Uint8Array(randomBytes(n));
const servers: Server[] = [];
afterEach(() => {
  for (const s of servers.splice(0)) s.close();
});

function listen(handler: (socket: Socket) => Promise<void>): Promise<number> {
  const server = createServer((socket) => {
    void handler(socket);
  });
  servers.push(server);
  return new Promise((resolve) =>
    server.listen(0, "127.0.0.1", () => resolve((server.address() as { port: number }).port)),
  );
}

function dial(port: number) {
  const socket = connect(port, "127.0.0.1");
  return new Promise<ReturnType<typeof nodeByteStream>>((resolve, reject) => {
    socket.once("connect", () => resolve(nodeByteStream(socket)));
    socket.once("error", reject);
  });
}

function nameList(names: string[]) {
  return sshString(names.join(","));
}

function serverKexInit(hostKeys: string[], kex = ["curve25519-sha256"]) {
  return concatBytes([
    new Uint8Array([20]),
    rand(16),
    nameList(kex),
    nameList(hostKeys),
    nameList(["aes128-ctr"]),
    nameList(["aes128-ctr"]),
    nameList(["hmac-sha2-256"]),
    nameList(["hmac-sha2-256"]),
    nameList(["none"]),
    nameList(["none"]),
    nameList([]),
    nameList([]),
    new Uint8Array([0]),
    sshUint32(0),
  ]);
}

async function readClientPacket(reader: BufferedReader) {
  const length = new SshReader(await reader.exact(4)).uint32();
  const body = await reader.exact(length);
  return body.subarray(1, body.length - body[0]);
}

describe("probeSshHostKey", () => {
  it("reads K_S after offering libssh2's host-key order", async () => {
    const hostKey = ed25519PublicKeyBlob(rand(32));
    const seen: { hostKeyOffer?: string[]; kexInit?: Uint8Array } = {};
    const port = await listen(async (socket) => {
      const stream = nodeByteStream(socket);
      const reader = new BufferedReader(stream);
      await stream.write(utf8("Welcome banner\r\nSSH-2.0-OpenSSH_9.6\r\n"));
      await reader.until(utf8("\n"), 1000);
      const kexinit = await readClientPacket(reader);
      const r = new SshReader(kexinit.subarray(17));
      r.nameList();
      seen.hostKeyOffer = r.nameList();
      await stream.write(
        encodePacket(concatBytes([new Uint8Array([2]), sshString("ignored")]), rand),
      );
      await stream.write(encodePacket(serverKexInit(["rsa-sha2-512", "ssh-ed25519"]), rand));
      seen.kexInit = await readClientPacket(reader);
      await stream.write(
        encodePacket(
          concatBytes([
            new Uint8Array([31]),
            sshString(hostKey),
            sshString(rand(32)),
            sshString(rand(64)),
          ]),
          rand,
        ),
      );
    });
    const probed = await probeSshHostKey(await dial(port), { randomBytes: rand });
    expect(Buffer.from(probed.blob).equals(Buffer.from(hostKey))).toBe(true);
    expect(probed).toMatchObject({ keyType: "ssh-ed25519", algorithm: "ssh-ed25519" });
    expect(seen.hostKeyOffer).toEqual(LIBSSH2_HOST_KEY_ORDER);
    expect(seen.kexInit?.[0]).toBe(30);
    expect(new SshReader(seen.kexInit?.subarray(1) ?? new Uint8Array()).string().length).toBe(32);
  });

  it("reports a disconnect", async () => {
    const port = await listen(async (socket) => {
      const stream = nodeByteStream(socket);
      await stream.write(utf8("SSH-2.0-x\r\n"));
      await stream.write(
        encodePacket(
          concatBytes([new Uint8Array([1]), sshUint32(3), sshString("go away"), sshString("")]),
          rand,
        ),
      );
    });
    await expect(probeSshHostKey(await dial(port), { randomBytes: rand })).rejects.toThrow(
      "go away",
    );
  });

  it("rejects a server with no common host key type", async () => {
    const port = await listen(async (socket) => {
      const stream = nodeByteStream(socket);
      await stream.write(utf8("SSH-2.0-x\r\n"));
      await stream.write(encodePacket(serverKexInit(["ssh-dss"]), rand));
    });
    await expect(probeSshHostKey(await dial(port), { randomBytes: rand })).rejects.toThrow(
      "host key type",
    );
  });
});
