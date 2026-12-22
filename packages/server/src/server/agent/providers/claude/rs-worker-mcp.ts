// Claude owns this SDK server for one query. The RS daemon still owns the
// caller-filtered registry and routed tool execution. Its /mcp endpoint is
// stateless, so a worker can keep serving after a daemon handover.
import { McpServer, specTypeSchemas } from "@modelcontextprotocol/server";
import { z } from "zod";
import { PASEO_MCP_SERVER_NAME } from "../../runtime-mcp-config.js";

const response = z.union([
  z.object({ error: z.object({ message: z.string() }) }),
  z.object({ result: z.unknown() }),
]);
const progress = z.object({
  method: z.literal("notifications/progress"),
  params: z.looseObject({}),
});
type Progress = z.infer<typeof progress>;

// The daemon streams a call that carries a progress token: updates while the
// tool runs, then the reply. Every event is one `data:` line. Other replies are JSON.
async function readReply(res: Response, onProgress: (note: Progress) => Promise<void>) {
  if (!res.body || !res.headers.get("content-type")?.startsWith("text/event-stream")) {
    return response.parse(await res.json());
  }
  const reader = res.body.pipeThrough(new TextDecoderStream()).getReader();
  let buffer = "";
  for (let read = await reader.read(); !read.done; read = await reader.read()) {
    buffer += read.value;
    const lines = buffer.split("\n");
    buffer = lines.pop() ?? "";
    for (const line of lines) {
      if (!line.startsWith("data:")) continue;
      const event: unknown = JSON.parse(line.slice("data:".length));
      const note = progress.safeParse(event);
      if (!note.success) return response.parse(event);
      await onProgress(note.data);
    }
  }
  throw new Error("Paseo MCP closed the stream without a reply");
}

export function createWorkerPaseoServer(endpoint: {
  url: string;
  headers: Record<string, string>;
}): McpServer {
  const server = new McpServer({ name: PASEO_MCP_SERVER_NAME, version: "2.0.0" });
  let id = 0;
  async function forward(
    method: "tools/list" | "tools/call",
    params: unknown,
    signal: AbortSignal,
    onProgress: (note: Progress) => Promise<void>,
  ) {
    const res = await fetch(endpoint.url, {
      method: "POST",
      headers: {
        ...endpoint.headers,
        Accept: "application/json, text/event-stream",
        "Content-Type": "application/json",
      },
      body: JSON.stringify({ jsonrpc: "2.0", method, params: params ?? {}, id: ++id }),
      redirect: "error",
      signal,
    });
    if (!res.ok) throw new Error(`Paseo MCP returned HTTP ${res.status}`);
    const reply = await readReply(res, onProgress);
    if ("error" in reply) throw new Error(reply.error.message);
    return reply.result;
  }

  // Keep the daemon's JSON Schemas intact, including unions and references.
  server.server.registerCapabilities({ tools: {} });
  server.server.setRequestHandler("tools/list", async (request, ctx) => {
    const result = await forward(
      request.method,
      request.params,
      ctx.mcpReq.signal,
      ctx.mcpReq.notify,
    );
    const parsed = specTypeSchemas.ListToolsResult["~standard"].validate(result);
    if (parsed.issues) throw new Error("Invalid Paseo MCP tool list");
    return parsed.value;
  });
  server.server.setRequestHandler("tools/call", async (request, ctx) => {
    const result = await forward(
      request.method,
      request.params,
      ctx.mcpReq.signal,
      ctx.mcpReq.notify,
    );
    const parsed = specTypeSchemas.CallToolResult["~standard"].validate(result);
    if (parsed.issues) throw new Error("Invalid Paseo MCP tool result");
    return parsed.value;
  });
  return server;
}
