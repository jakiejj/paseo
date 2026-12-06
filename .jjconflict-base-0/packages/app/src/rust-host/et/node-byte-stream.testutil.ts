// Test helper: a ByteStream over a Node socket, standing in for the native tunnel stream.

import type { Socket } from "node:net";
import type { ByteStream } from "./byte-stream";

export function nodeByteStream(socket: Socket): ByteStream {
  const queue: Uint8Array[] = [];
  let ended = false;
  let failure: Error | null = null;
  let waiter: (() => void) | null = null;
  const wake = () => {
    const w = waiter;
    waiter = null;
    w?.();
  };
  socket.on("data", (chunk: Buffer) => {
    queue.push(new Uint8Array(chunk));
    wake();
  });
  socket.on("end", () => {
    ended = true;
    wake();
  });
  socket.on("close", () => {
    ended = true;
    wake();
  });
  socket.on("error", (error) => {
    failure = error;
    wake();
  });
  return {
    async read(maxBytes) {
      if (queue.length === 0 && !ended && !failure) {
        await new Promise<void>((resolve) => (waiter = resolve));
      }
      if (queue.length > 0) {
        const head = queue[0];
        if (head.length <= maxBytes) {
          queue.shift();
          return head;
        }
        queue[0] = head.subarray(maxBytes);
        return head.subarray(0, maxBytes);
      }
      if (failure) throw failure;
      return null;
    },
    write(data) {
      return new Promise<void>((resolve, reject) => {
        let settled = false;
        const finish = (error?: Error | null) => {
          if (settled) return;
          settled = true;
          if (error) reject(error);
          else resolve();
        };
        socket.write(data, finish);
      });
    },
    close() {
      socket.destroy();
    },
  };
}
