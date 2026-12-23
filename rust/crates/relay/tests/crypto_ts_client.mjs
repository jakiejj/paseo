// The TypeScript client side of crypto_interop.rs.
// Usage: node crypto_ts_client.mjs <scenario> <ws url> <daemon public key> <bytes>
// Prints one JSON line with what the client saw.
import { createHash, randomBytes } from "node:crypto";
import { promisify } from "node:util";
import { WebSocket } from "ws";
import { openClientSecureChannel } from "../../../../packages/relay/dist/e2ee.js";

const [scenario, url, daemonPublicKeyB64, bytesText] = process.argv.slice(2);
const totalBytes = Number(bytesText);
const CHUNK_BYTES = 50_000;

const socket = new WebSocket(url, { perMessageDeflate: false });
socket.binaryType = "arraybuffer";
const closed = new Promise((resolve) => {
  socket.on("close", (code, reason) => resolve({ code, reason: reason.toString() }));
});
await new Promise((resolve, reject) => {
  socket.on("open", resolve);
  socket.on("error", reject);
});

const rawSend = promisify(socket.send.bind(socket));

const readies = [];
let hello = null;
let wrapRecord = (record) => record;
const transport = {
  send(data) {
    if (hello === null) hello = data;
    return rawSend(typeof data === "string" ? data : wrapRecord(data));
  },
  close: (code, reason) => socket.close(code, reason),
  onmessage: null,
  onclose: null,
  onerror: null,
};
socket.on("message", (data, isBinary) => {
  const payload = isBinary ? data : Buffer.from(data).toString("utf8");
  if (!isBinary && payload.includes("e2ee_ready")) readies.push(payload);
  transport.onmessage?.({ data: payload, isBinary });
});
socket.on("close", (code, reason) => transport.onclose?.(code, reason.toString()));

const received = createHash("sha256");
let receivedBytes = 0;
let receivedAll;
const allReceived = new Promise((resolve) => (receivedAll = resolve));
let opened;
const open = new Promise((resolve) => (opened = resolve));
const errors = [];
const channel = await openClientSecureChannel(transport, {
  daemonPublicKeyB64,
  minimumMode: "protected",
  events: {
    onopen: () => opened(),
    onerror: (error) => errors.push(error.message),
    onmessage: (data) => {
      const bytes = new Uint8Array(data);
      received.update(bytes);
      receivedBytes += bytes.byteLength;
      if (receivedBytes >= totalBytes) receivedAll();
    },
  },
});
await open;

const sent = createHash("sha256");
async function exchange() {
  for (let left = totalBytes; left > 0; ) {
    const chunk = randomBytes(Math.min(left, CHUNK_BYTES));
    sent.update(chunk);
    left -= chunk.byteLength;
    await channel.send(new Uint8Array(chunk).buffer);
  }
  await allReceived;
}

switch (scenario) {
  case "exchange":
    await exchange();
    channel.close();
    break;
  case "base64-records":
    wrapRecord = (record) => Buffer.from(record).toString("base64");
    await exchange();
    channel.close();
    break;
  case "replayed-hello":
    await rawSend(hello);
    await exchange();
    await rawSend(hello);
    while (readies.length < 3) await new Promise((resolve) => setTimeout(resolve, 5));
    channel.close();
    break;
  case "changed-hello":
    await exchange();
    await rawSend(hello.replace('"key":"', '"key":"A'));
    break;
  case "tampered-record":
    await exchange();
    wrapRecord = (record) => {
      const bytes = new Uint8Array(record);
      bytes[bytes.length - 1] ^= 1;
      return bytes;
    };
    await channel.send(new Uint8Array([1, 2, 3]).buffer);
    break;
  case "duplicated-record": {
    let copy = null;
    wrapRecord = (record) => (copy = record);
    await exchange();
    await rawSend(copy);
    break;
  }
  default:
    throw new Error(`unknown scenario ${scenario}`);
}

const close = await closed;
console.log(
  JSON.stringify({
    mode: channel.securityMode(),
    sent: sent.digest("hex"),
    received: received.digest("hex"),
    receivedBytes,
    readies: readies.length,
    distinctReadies: new Set(readies).size,
    errors,
    close,
  }),
);
