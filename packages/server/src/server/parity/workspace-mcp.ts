import { fetch as undiciFetch } from "undici";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StreamableHTTPClientTransport } from "@modelcontextprotocol/sdk/client/streamableHttp.js";
import { z } from "zod";

export async function workspaceTools(url: URL, requestInit: RequestInit) {
  const client = new Client({ name: "workspace-parity", version: "1" });
  // Use the same undici as ownerRequest's socket dispatcher. Mixing it with
  // Node's bundled fetch can drop response headers, including Content-Type.
  await client.connect(
    new StreamableHTTPClientTransport(url, {
      requestInit,
      fetch: undiciFetch as unknown as typeof fetch,
    }),
  );
  return {
    async call(name: string, args: Record<string, unknown>) {
      const result = await client.callTool({ name, arguments: args });
      if (result.isError) throw new Error(name + " failed " + JSON.stringify(result.content));
      return z.record(z.string(), z.unknown()).parse(result.structuredContent);
    },
    close: () => client.close(),
  };
}
