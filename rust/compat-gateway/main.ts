import { createServer } from "node:http";
import { WebSocket, WebSocketServer } from "ws";
import pino from "pino";
import { DEFAULT_RELAY_ENDPOINT } from "@getpaseo/protocol/daemon-endpoints";
import {
  startRelayTransport,
  type RelaySocketLike,
} from "../../packages/server/dist/server/server/relay-transport.js";
import { admitSecuredRelaySocket } from "../../packages/server/dist/server/server/websocket/secure-relay-ingress.js";
import { bridgeRelayIdentity, resolvePhoneToken } from "./relay-pairing";
import { WSInboundMessageSchema, type WSInboundMessage } from "@getpaseo/protocol/messages";
import {
  PaseoClient,
  type Agent,
  type Project,
  type TimelineItem,
  type Workspace,
} from "../client-ts/src";
import {
  iso,
  toAgentSnapshot,
  toPermissionRequest,
  toPlacement,
  toProjectDescriptor,
  toWorkspaceDescriptor,
  type WorkspaceBucket,
} from "../app-adapter/src/map";
import type { TimelineItem as AdapterItem } from "../app-adapter/src/wire";

type Request = Extract<WSInboundMessage, { type: "session" }>["message"];
const PAGE = { nextCursor: null, prevCursor: null, hasMore: false };
const EPOCH = "rs-gateway-v1";
const MAX_PENDING = 32;
const MAX_TIMELINES = 16;

function textItem(item: TimelineItem) {
  if (item.kind !== "assistant_message" && item.kind !== "user_message" && item.kind !== "thought")
    return null;
  const data = item.data as { text?: unknown } | null;
  if (typeof data?.text !== "string") return null;
  return {
    type: item.kind === "thought" ? "reasoning" : item.kind,
    text: data.text,
    messageId: item.id,
  };
}

function permission(item: TimelineItem, provider: string) {
  return toPermissionRequest(item as AdapterItem, provider);
}

function servePeer(
  peer: RelaySocketLike,
  upstreamUrl: string,
  authenticate: (password: string) => string | undefined | Promise<string | undefined>,
  relayServerId?: string,
) {
  let upstream: WebSocket | undefined;
  let rs: PaseoClient | undefined;
  let started = false;
  let pending = 0;
  const agentRows = new Map<string, Agent>();
  const workspaceRows = new Map<string, Workspace>();
  const projectRows = new Map<string, Project>();
  const timelines = new Map<string, { close(): void }>();
  let timelineChanges = Promise.resolve();
  const directories = new Map<string, string>();
  const hostName = "Bakery RS";
  const deadline = setTimeout(() => peer.close(1008, "Handshake timed out"), 8000);

  function send(frame: object) {
    if (peer.readyState !== WebSocket.OPEN) return;
    if ((peer.bufferedAmount ?? 0) > 4 * 1024 * 1024) {
      peer.close(1013, "Client is too slow");
      return;
    }
    void Promise.resolve(peer.send(JSON.stringify(frame))).catch(() => peer.terminate());
  }
  function message(type: string, payload: object) {
    send({ type: "session", message: { type, payload } });
  }
  peer.on("error", () => peer.terminate());
  peer.on("close", () => {
    clearTimeout(deadline);
    upstream?.terminate();
    timelines.clear();
  });

  function snapshot(agent: Agent, permissions: ReturnType<typeof toPermissionRequest>[] = []) {
    const workspace = workspaceRows.get(agent.workspace_id);
    return toAgentSnapshot(agent, { workspace, pendingPermissions: permissions });
  }
  function placement(agent: Agent) {
    const workspace = workspaceRows.get(agent.workspace_id);
    return workspace ? toPlacement(workspace, projectRows.get(workspace.project_id)) : null;
  }
  function workspaceView(workspace: Workspace) {
    const agents = [...agentRows.values()].filter(
      (agent) => agent.workspace_id === workspace.id && !agent.archived,
    );
    let status: WorkspaceBucket = "done";
    if (agents.some((a) => a.status === "blocked")) status = "needs_input";
    else if (agents.some((a) => a.status === "running" || a.status === "starting"))
      status = "running";
    else if (agents.some((a) => a.status === "error")) status = "failed";
    const activity = agents.reduce((max, agent) => Math.max(max, agent.updated_at), 0);
    return toWorkspaceDescriptor(
      workspace,
      projectRows.get(workspace.project_id),
      status,
      activity || null,
    );
  }
  async function refreshDirectories(client: PaseoClient) {
    const [agents, workspaces, projects] = await Promise.all([
      // The app hides background items; RS lists them unless `background: false`.
      client.call("agent.list", { background: false }),
      client.call("workspace.list", { background: false }),
      client.call("project.list", {}),
    ]);
    for (const p of projects) projectRows.set(p.id, p);
    for (const w of workspaces) workspaceRows.set(w.id, w);
    for (const a of agents) agentRows.set(a.id, a);
    return { agents, workspaces, projects };
  }

  async function setTimeline(client: PaseoClient, id: string) {
    if (timelines.has(id)) return;
    const agent = await client.call("agent.get", { id });
    const pendingApprovals = new Set<string>();
    const subscription = await client.subscribe(
      "agent.timeline",
      { id },
      {
        delta(delta) {
          if (delta.op !== "upsert") return;
          const item = delta.item;
          if (item.kind === "permission") {
            if (item.done) {
              pendingApprovals.delete(item.id);
            } else if (!pendingApprovals.has(item.id)) {
              pendingApprovals.add(item.id);
              const request = permission(item, agent.provider);
              message("agent_permission_request", { agentId: id, request });
            }
            return;
          }
          // Forward complete rows. RS append deltas may revise the same row
          // index, which the legacy stream cursor treats as already delivered.
          if (item.done) {
            const row = textItem(item);
            if (row)
              message("agent_stream", {
                agentId: id,
                seq: item.index,
                epoch: EPOCH,
                timestamp: iso(item.created_at),
                event: { type: "timeline", provider: agent.provider, item: row },
              });
          }
        },
        resync() {
          peer.close(1012, "Timeline snapshot needed");
        },
      },
    );
    for (const item of subscription.snapshot ?? []) {
      if (item.kind === "permission" && !item.done) pendingApprovals.add(item.id);
    }
    timelines.set(id, subscription);
  }

  async function listAgents(
    client: PaseoClient,
    req: Extract<Request, { type: "fetch_agents_request" | "fetch_agent_history_request" }>,
  ) {
    const { agents } = await refreshDirectories(client);
    const entries = agents
      .filter(
        (a) =>
          req.type === "fetch_agent_history_request" || req.filter?.includeArchived || !a.archived,
      )
      .flatMap((a) => {
        const project = placement(a);
        return project ? [{ agent: snapshot(a), project }] : [];
      });
    if (req.type === "fetch_agents_request" && req.subscribe)
      directories.set("agents", "bridge-agents");
    message(
      req.type === "fetch_agents_request"
        ? "fetch_agents_response"
        : "fetch_agent_history_response",
      {
        requestId: req.requestId,
        entries,
        pageInfo: PAGE,
        ...(directories.has("agents") && req.type === "fetch_agents_request"
          ? { subscriptionId: directories.get("agents") }
          : {}),
      },
    );
  }

  async function getTimeline(
    client: PaseoClient,
    req: Extract<Request, { type: "fetch_agent_timeline_request" }>,
  ) {
    const direction = req.direction ?? "tail";
    const staleCursor = !!req.cursor && req.cursor.epoch !== EPOCH;
    const seq = staleCursor ? undefined : req.cursor?.seq;
    const id = req.agentId;
    const limit = Math.min(req.limit || 200, 1000);
    const [agent, page] = await Promise.all([
      client.call("agent.get", { id }),
      direction === "after" && seq !== undefined
        ? client.call("agent.timeline.get", { id, after: seq, limit }).then((items) => ({
            items: Array.isArray(items) ? items : [],
            has_more: false,
          }))
        : client.call("agent.timeline.page", {
            id,
            before: direction === "before" ? seq : undefined,
            limit,
          }),
    ]);
    const entries = page.items.flatMap((row) => {
      const item = textItem(row);
      return item
        ? [
            {
              provider: agent.provider,
              item,
              timestamp: iso(row.created_at),
              seqStart: row.index,
              seqEnd: row.index,
              sourceSeqRanges: [{ startSeq: row.index, endSeq: row.index }],
              collapsed: ["identity"],
            },
          ]
        : [];
    });
    const first = page.items[0]?.index;
    const last = page.items.at(-1)?.index;
    const cursor = (value: number | undefined) =>
      value === undefined ? null : { epoch: EPOCH, seq: value };
    message("fetch_agent_timeline_response", {
      requestId: req.requestId,
      agentId: id,
      agent: snapshot(agent),
      direction,
      projection: req.projection ?? "projected",
      epoch: EPOCH,
      staleCursor,
      reset: staleCursor,
      gap: false,
      startCursor: cursor(first),
      endCursor: cursor(last),
      window: {
        minSeq: first ?? 0,
        maxSeq: last ?? 0,
        nextSeq: last === undefined ? 0 : last + 1,
      },
      hasOlder: page.has_more,
      hasNewer: direction === "after" && page.items.length === limit,
      entries,
      error: null,
    });
  }

  async function setTimelines(
    client: PaseoClient,
    req: Extract<Request, { type: "agent.timeline.set_subscription.request" }>,
  ) {
    if (req.agentIds.length > MAX_TIMELINES) throw Error("Too many timeline subscriptions");
    const change = timelineChanges.then(async () => {
      for (const [id, sub] of timelines)
        if (!req.agentIds.includes(id)) {
          sub.close();
          timelines.delete(id);
        }
      for (const id of req.agentIds) await setTimeline(client, id);
      message("agent.timeline.set_subscription.response", {
        requestId: req.requestId,
        agentIds: req.agentIds,
      });
      return undefined;
    });
    timelineChanges = change.catch(() => {});
    await change;
  }

  async function sendPrompt(
    client: PaseoClient,
    req: Extract<Request, { type: "send_agent_message_request" }>,
  ) {
    if (
      req.images?.length ||
      req.attachments?.length ||
      req.sessionMode ||
      req.sourceAgentId ||
      req.sourceAgentServerId
    ) {
      throw Error("The compatibility bridge accepts plain text prompts");
    }
    const result = await client.call("agent.prompt", {
      id: req.agentId,
      text: req.text,
      op: req.messageId,
    });
    message("send_agent_message_response", {
      requestId: req.requestId,
      agentId: req.agentId,
      accepted: true,
      error: null,
      ...(result.queued
        ? { deliveryStatus: "queued", messageId: result.prompt, activeTurnBehavior: "queue" }
        : {}),
    });
  }

  async function answerPermission(
    client: PaseoClient,
    req: Extract<Request, { type: "agent_permission_response" }>,
  ) {
    const rows = await client.call("agent.permissions", { id: req.agentId });
    const row = rows.find((p) => p.request_id === req.requestId);
    if (!row || row.questions?.length)
      throw Error("The approval is unavailable through the compatibility bridge");
    const allow = req.response.behavior === "allow";
    const option = req.response.selectedActionId
      ? row.options.find((o) => o.id === req.response.selectedActionId)
      : row.options.find((o) => o.kind === (allow ? "allow_once" : "reject_once"));
    if (!option || option.kind.startsWith("allow") !== allow)
      throw Error("Choose a supported approval action");
    await client.call("agent.permission.respond", {
      id: req.agentId,
      request_id: req.requestId,
      option_id: option.id,
    });
    message("agent_permission_resolved", {
      agentId: req.agentId,
      requestId: req.requestId,
      resolution: req.response,
    });
  }

  async function dispatch(client: PaseoClient, req: Request) {
    switch (req.type) {
      case "fetch_agents_request":
      case "fetch_agent_history_request":
        await listAgents(client, req);
        break;
      case "fetch_workspaces_request": {
        const { workspaces, projects } = await refreshDirectories(client);
        if (req.subscribe) directories.set("workspaces", "bridge-workspaces");
        message("fetch_workspaces_response", {
          requestId: req.requestId,
          entries: workspaces.map(workspaceView),
          pageInfo: PAGE,
          subscriptionId: directories.get("workspaces"),
          emptyProjects: projects
            .filter((p) => !workspaces.some((w) => w.project_id === p.id))
            .map(toProjectDescriptor),
        });
        break;
      }
      case "fetch_agent_request": {
        const agent = await client.call("agent.get", { id: req.agentId });
        const { items } = await client.call("agent.timeline.page", { id: req.agentId, limit: 200 });
        const permissions = items
          .filter((i) => i.kind === "permission" && !i.done)
          .map((i) => permission(i, agent.provider));
        agentRows.set(agent.id, agent);
        message("fetch_agent_response", {
          requestId: req.requestId,
          agent: snapshot(agent, permissions),
          project: placement(agent),
          error: null,
        });
        break;
      }
      case "fetch_agent_timeline_request":
        await getTimeline(client, req);
        break;
      case "agent.timeline.set_subscription.request":
        await setTimelines(client, req);
        break;
      case "send_agent_message_request":
        await sendPrompt(client, req);
        break;
      case "agent_permission_response":
        await answerPermission(client, req);
        break;
      default:
        throw Error("This request is unavailable through the compatibility bridge");
    }
  }

  async function connect(frame: Extract<WSInboundMessage, { type: "hello" }>) {
    started = true;
    const password = frame.auth?.kind === "password" ? frame.auth.password : undefined;
    if (!password) {
      send({ type: "hello.rejected", reason: "password_required", accepts: ["password"] });
      peer.close(4401, "Password required");
      return;
    }
    const token = await authenticate(password);
    if (peer.readyState !== WebSocket.OPEN) return;
    if (!token) {
      send({ type: "hello.rejected", reason: "incorrect_password", accepts: ["password"] });
      peer.close(4401, "Incorrect password");
      return;
    }
    const socket = new WebSocket(upstreamUrl, {
      headers: { Authorization: "Bearer " + token },
      handshakeTimeout: 4000,
      perMessageDeflate: false,
      maxPayload: 32 * 1024 * 1024,
    });
    upstream = socket;
    socket.on("error", () => {});
    socket.on("unexpected-response", (_request, response) => {
      response.resume();
      if (response.statusCode === 401) {
        send({ type: "hello.rejected", reason: "incorrect_password", accepts: ["password"] });
        peer.close(4401, "Incorrect password");
      } else peer.close(1011, "RS daemon refused connection");
      socket.terminate();
    });
    socket.on("close", (code) => {
      if (code === 4003) {
        if (!rs) {
          send({ type: "hello.rejected", reason: "incorrect_password", accepts: ["password"] });
        }
        peer.close(4401, "Incorrect or revoked password");
      } else {
        peer.close(1012, "RS daemon disconnected");
      }
    });
    await new Promise<void>((resolve, reject) => {
      socket.once("open", resolve);
      socket.once("error", reject);
    });
    const client = new PaseoClient({
      send(data) {
        socket.send(data);
      },
      onMessage(handler) {
        socket.on("message", (data, isBinary) => {
          if (!isBinary) handler(data.toString());
        });
      },
      onClose(handler) {
        socket.once("close", handler);
      },
    });
    const welcome = await client.hello("original-app-compat");
    rs = client;
    clearTimeout(deadline);
    message("status", {
      status: "server_info",
      protocolVersion: Math.min(frame.protocolVersion, 1),
      serverId: relayServerId ?? "rs-bridge-" + welcome.host,
      hostname: hostName,
      version: "0.18.2",
      features: { selectiveAgentTimeline: true },
    });
    void refreshDirectories(client)
      .then(async () => {
        await client.subscribe(
          "agents",
          {},
          {
            delta(delta) {
              if (delta.op === "remove") agentRows.delete(delta.id);
              else agentRows.set(delta.item.id, delta.item);
              if (!directories.has("agents")) return;
              const subscriptionId = directories.get("agents");
              if (delta.op === "remove")
                message("agent_update", { kind: "remove", agentId: delta.id, subscriptionId });
              else
                message("agent_update", {
                  kind: "upsert",
                  agent: snapshot(delta.item),
                  project: placement(delta.item),
                  subscriptionId,
                });
            },
          },
        );
        return client.subscribe(
          "workspaces",
          {},
          {
            delta(delta) {
              if (delta.op === "remove") workspaceRows.delete(delta.id);
              else workspaceRows.set(delta.item.id, delta.item);
              if (!directories.has("workspaces")) return;
              const subscriptionId = directories.get("workspaces");
              if (delta.op === "remove")
                message("workspace_update", {
                  kind: "remove",
                  workspaceId: delta.id,
                  subscriptionId,
                });
              else
                message("workspace_update", {
                  kind: "upsert",
                  workspace: workspaceView(delta.item),
                  subscriptionId,
                });
            },
          },
        );
      })
      .catch(() => peer.close(1011, "Could not subscribe to RS directories"));
  }

  peer.on("message", async (raw, binary) => {
    if (binary || !(typeof raw === "string" || Buffer.isBuffer(raw)) || ++pending > MAX_PENDING) {
      peer.close(1008, "Unsupported frame or too many requests");
      return;
    }
    try {
      const parsed = WSInboundMessageSchema.safeParse(JSON.parse(raw.toString()));
      if (!parsed.success) {
        peer.close(1008, "Invalid Paseo message");
        return;
      }
      const frame = parsed.data;
      if (frame.type === "hello" && !started) {
        await connect(frame);
      } else if (frame.type === "ping") {
        send({ type: "pong" });
      } else if (frame.type === "session" && rs) {
        const req = frame.message;
        try {
          await dispatch(rs, req);
        } catch (error) {
          const description = error instanceof Error ? error.message : "Bridge request failed";
          if ("requestId" in req && typeof req.requestId === "string") {
            message("rpc_error", {
              requestId: req.requestId,
              requestType: req.type,
              error: description,
              code: "handler_error",
            });
          }
        }
      }
    } catch {
      peer.close(1011, "Bridge connection failed");
    } finally {
      pending--;
    }
  });
}

const [portArg = "17770", upstream = "ws://127.0.0.1:6866/ws"] = process.argv.slice(2);
const port = Number(portArg);
if (!Number.isInteger(port) || port < 1024 || port > 65535)
  throw Error("Invalid bridge listen port");
if (!/^ws:\/\/127\.0\.0\.1:\d+\/ws$/.test(upstream))
  throw Error("The RS upstream must be a loopback ws:// URL");

const http = createServer((req, res) => {
  res.writeHead(req.url === "/api/health" ? 200 : 404, { "Content-Type": "text/plain" });
  res.end(req.url === "/api/health" ? "ok\n" : "not found\n");
});
const server = new WebSocketServer({
  noServer: true,
  maxPayload: 2 * 1024 * 1024,
  perMessageDeflate: false,
});
http.on("upgrade", (req, socket, head) => {
  if (
    req.url !== "/ws" ||
    server.clients.size >= 12 ||
    (req.headers.origin && req.headers.origin !== "paseo://app")
  ) {
    socket.destroy();
    return;
  }
  server.handleUpgrade(req, socket, head, (peer) => {
    servePeer(peer, upstream, (password) => password);
  });
});
http.listen(port, "127.0.0.1", () => console.log(`Paseo RS bridge listening on 127.0.0.1:${port}`));

async function startPhoneRelay(home: string) {
  const { serverId, keyPair } = await bridgeRelayIdentity(home);
  const logger = pino({ level: "info" });
  let active = 0;
  const relay = startRelayTransport({
    logger,
    serverId,
    relayEndpoint: DEFAULT_RELAY_ENDPOINT,
    relayUseTls: true,
    async attachSocket(raw) {
      if (active >= 12 || raw.readyState !== WebSocket.OPEN) {
        raw.terminate();
        return;
      }
      active++;
      raw.once("close", () => active--);
      await admitSecuredRelaySocket(
        raw,
        { daemonKeyPair: keyPair, logger, requireProtectedMode: () => true },
        async ({ socket }) =>
          servePeer(socket, upstream, (password) => resolvePhoneToken(home, password), serverId),
      );
    },
  });

  const stop = () => {
    void relay.stop().finally(() => process.exit());
  };
  process.once("SIGINT", stop);
  process.once("SIGTERM", stop);
}

const relayHome = process.env.PASEO_RS_BRIDGE_RELAY_HOME;
if (relayHome) {
  void startPhoneRelay(relayHome).catch(() => {
    console.error("Could not initialize the bridge relay");
    process.exit(1);
  });
}
