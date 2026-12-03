import { afterEach, beforeEach, describe, expect, it } from "vitest";
import {
  DaemonAuthenticationError,
  DaemonClient,
  type TerminalStreamEvent,
} from "../src/daemon-client";
import { Connection } from "../src/connection";
import { DaemonRpcError } from "../src/errors";
import {
  createWebSocketTransportFactory,
  defaultWebSocketFactory,
} from "../src/websocket-transport";
import { createHostChannelTransport } from "../src/hosts";
import { createPaseoApi } from "../src/index";
import {
  diffParams,
  questionAnswers,
  toAgentSnapshot,
  toPermissionRequest,
  toToolCallItem,
  workspaceBucket,
} from "../src/map";
import {
  type Agent,
  type Attention,
  FRAME_END,
  type Project,
  type SetupSummary,
  type Terminal,
  type TimelineItem,
  type Workspace,
  type WorkspaceSetup,
} from "../src/wire";
import { FakeCollection, FakeDaemon, FakeError, type Json, until } from "./fake-server";

const project: Project = { id: "p1", path: "/repo", name: "repo", git: true, created_at: 1 };
const workspace: Workspace = {
  id: "w1",
  project_id: "p1",
  kind: "main",
  path: "/repo",
  title: "repo",
  branch: "main",
  archived: false,
  created_by_daemon: false,
  created_at: 1,
};

function agent(id: string, status: Agent["status"] = "idle", updated = 10): Agent {
  return {
    id,
    workspace_id: "w1",
    provider: "claude",
    title: `agent ${id}`,
    status,
    capabilities: [],
    archived: false,
    created_at: 1,
    updated_at: updated,
  };
}

let daemon: FakeDaemon;
let agents: FakeCollection<Agent>;
let attention: FakeCollection<Attention>;
let terminals: FakeCollection<Terminal>;
let setups: FakeCollection<SetupSummary>;
const clients: DaemonClient[] = [];

function client(
  overrides: Partial<ConstructorParameters<typeof DaemonClient>[0]> = {},
): DaemonClient {
  const c = new DaemonClient({
    url: daemon.url,
    clientId: "test",
    password: daemon.token,
    reconnect: { baseDelayMs: 10, maxDelayMs: 20 },
    ...overrides,
  });
  clients.push(c);
  return c;
}

function agentSubs(): Json[] {
  return daemon.received.filter((m) => m.sub === "agents");
}

function indexBelow(before: number): (t: TimelineItem) => boolean {
  return (t) => t.index < before;
}

function isOutput(e: { type: string }): boolean {
  return e.type === "output";
}

function calls(method: string): Json[] {
  return daemon.received.filter((m) => m.call === method);
}

beforeEach(async () => {
  daemon = new FakeDaemon();
  await daemon.start();
  daemon.methods.set("host.info", () => ({
    id: "host-a",
    name: "laptop",
    version: "0.0.0-test",
    protocol: 1,
    capabilities: ["dictation"],
  }));
  daemon.methods.set("workspace.list", () => [workspace]);
  daemon.methods.set("project.list", () => [project]);
  new FakeCollection<Project>(daemon, "projects").upsert(project, { skipSend: true });
  new FakeCollection<Workspace>(daemon, "workspaces").upsert(workspace, { skipSend: true });
  attention = new FakeCollection<Attention>(daemon, "attention");
  agents = new FakeCollection<Agent>(daemon, "agents");
  terminals = new FakeCollection<Terminal>(daemon, "terminals");
  setups = new FakeCollection<SetupSummary>(daemon, "workspace.setups");
});

afterEach(async () => {
  for (const c of clients.splice(0)) await c.close();
  await daemon.stop();
});

describe("connection", () => {
  it("sends hello, maps welcome and host.info to server_info", async () => {
    const c = client();
    const statuses: unknown[] = [];
    c.on("status", (m) => statuses.push(m));
    await c.connect();
    await until(() => c.getLastServerInfoMessage() !== null);
    const info = c.getLastServerInfoMessage()!;
    expect(info.serverId).toBe("host-a");
    expect(info.hostname).toBe("laptop");
    expect(info.capabilities?.voice?.dictation.enabled).toBe(true);
    // The app refuses terminals, All changes and Add project without these.
    expect(info.features).toMatchObject({
      "terminal-restore-modes": true,
      checkoutDiffAll: true,
      projectAdd: true,
      stableProjectIdentity: true,
    });
    expect(statuses).toHaveLength(1);
    const hello = daemon.received.find((m) => m.hello) as {
      hello: { protocol: number; codecs: string[] };
    };
    expect(hello.hello).toMatchObject({ protocol: 1, codecs: ["deflate"] });
    // This fake picks no codec unless told to, so frames stay plain.
    expect(daemon.negotiated).toEqual([undefined]);
  });

  it("rejects a wrong token as an auth failure", async () => {
    const c = client({ password: "nope" });
    await expect(c.connect()).rejects.toBeInstanceOf(DaemonAuthenticationError);
    expect(c.authFailureReason).toBe("incorrect_password");
  });

  it("connects with the local credential, which wins over the password", async () => {
    let reads = 0;
    const c = client({
      password: "stale",
      localCredential: async () => {
        reads += 1;
        return daemon.token;
      },
    });
    await c.connect();
    expect(c.getConnectionState().status).toBe("connected");
    expect(reads).toBe(1);
  });

  it("falls back to the password when the local credential has none", async () => {
    const c = client({ localCredential: () => undefined });
    await c.connect();
    expect(c.getConnectionState().status).toBe("connected");
  });

  it("treats a 4003 close (token revoked) as an auth failure and stops reconnecting", async () => {
    const c = client();
    await c.connect();
    daemon.closeClients(4003, "token revoked");
    await until(() => c.authFailureReason !== null);
    expect(c.authFailureReason).toBe("incorrect_password");
    await new Promise((r) => setTimeout(r, 100));
    expect(c.getConnectionState().status).toBe("disconnected");
  });
});

describe("calls", () => {
  it("maps old requests onto API.md methods", async () => {
    daemon.methods.set("agent.create", (params) => ({ ...agent("a9"), ...params, id: "a9" }));
    daemon.methods.set("agent.prompt", () => null);
    daemon.methods.set("agent.cancel", () => null);
    const c = client();
    await c.connect();
    const created = await c.createAgent({
      cwd: "/repo/",
      provider: "claude",
      initialPrompt: "hi",
      idempotencyKey: "op-1",
    });
    expect(created.id).toBe("a9");
    expect(calls("agent.create")[0].params).toEqual({
      workspace_id: "w1",
      provider: "claude",
      prompt: "hi",
      op: "op-1",
    });
    await c.sendAgentMessage("a9", "more", { images: [{ data: "aGk=", mimeType: "image/png" }] });
    expect(calls("agent.prompt")[0].params).toEqual({
      id: "a9",
      text: "more",
      images: [{ mime: "image/png", base64: "aGk=" }],
    });
    await c.sendAgentMessage("a9", "again", { messageId: "m-1" });
    expect(calls("agent.prompt")[1].params).toEqual({
      id: "a9",
      text: "again",
      images: [],
      op: "m-1",
    });
    await c.cancelAgent("a9");
    expect(calls("agent.cancel")[0].params).toEqual({ id: "a9" });
  });

  it("passes daemon errors through with their code", async () => {
    daemon.methods.set("agent.cancel", () => {
      throw new FakeError("not_found", "no agent");
    });
    const c = client();
    await c.connect();
    const err = await c.cancelAgent("x").catch((e) => e);
    expect(err).toBeInstanceOf(DaemonRpcError);
    expect(err.code).toBe("not_found");
  });

  it("answers unported features with a not-supported error, not a crash", async () => {
    const c = client() as unknown as Record<string, (...a: unknown[]) => unknown>;
    const err = (await (c.checkoutPrCreate("/repo", { title: "x" }) as Promise<unknown>).catch(
      (e) => e,
    )) as DaemonRpcError;
    expect(err.code).toBe("unsupported");
    expect(err.message).toMatch(/not supported by this host/);
    expect(c.supportsDrain).toBe(false);
    const sub = c.observeSchedules?.() as { ready: Promise<unknown> } | undefined;
    if (sub) await expect(sub.ready).rejects.toThrow(/not supported/);
    const api = createPaseoApi(client());
    await expect((api.agents.list as () => Promise<unknown>)()).rejects.toThrow(/not supported/);
  });
});

describe("subscriptions", () => {
  it("lists agents, maps deltas to agent_update, resumes after a drop", async () => {
    agents.upsert(agent("a1"), { skipSend: true });
    const c = client();
    await c.connect();
    const sub = c.observeAgents({});
    const updates: Json[] = [];
    sub.subscribe({ snapshot: () => {}, update: (m) => updates.push(m as unknown as Json) });
    const first = await sub.ready;
    expect(first.entries.map((e) => e.agent.id)).toEqual(["a1"]);
    expect(first.entries[0].project.checkout.cwd).toBe("/repo");

    agents.upsert(agent("a2", "running", 20));
    await until(() => updates.length === 1);
    expect(updates[0]).toMatchObject({
      type: "agent_update",
      payload: { kind: "upsert", agent: { id: "a2" } },
    });

    // Drop the socket; publish while the client is away; it resumes with `from`.
    const subsBefore = daemon.received.filter((m) => m.sub === "agents").length;
    daemon.dropClients();
    await until(() => c.getConnectionState().status === "disconnected");
    agents.remove("a1");
    await until(() => updates.length === 2);
    expect(updates[1]).toMatchObject({
      type: "agent_update",
      payload: { kind: "remove", agentId: "a1" },
    });
    const resub = daemon.received.filter((m) => m.sub === "agents").slice(subsBefore);
    expect(resub[0].from).toBe(2);
  });

  it("takes a fresh snapshot on resync", async () => {
    agents.upsert(agent("a1"), { skipSend: true });
    const c = client();
    await c.connect();
    const sub = c.observeAgents({});
    await sub.ready;
    agents.items.set("a3", agent("a3"));
    daemon.resync("agents", {});
    // The client re-subscribes without `from`; the fresh snapshot reaches the mirror.
    await until(() => agentSubs().length === 2);
    expect(agentSubs()[1].from).toBeUndefined();
    // The re-subscribe arriving does not mean its snapshot has been applied yet.
    let ids: string[] = [];
    const deadline = Date.now() + 3000;
    while (!ids.includes("a3") && Date.now() < deadline) {
      ids = (await c.fetchAgents()).entries.map((e) => e.agent.id);
      await new Promise((r) => setTimeout(r, 5));
    }
    const listed = await c.fetchAgents();
    expect(listed.entries.map((e) => e.agent.id).sort()).toEqual(["a1", "a3"]);
  });

  it("projects the timeline as contiguous suffix chunks and answers permissions by option", async () => {
    const timeline = new FakeCollection<TimelineItem>(daemon, "agent.timeline", { id: "a1" });
    daemon.methods.set("agent.timeline.page", () => ({
      items: [...timeline.items.values()],
      has_more: false,
    }));
    const pending: Json[] = [];
    daemon.methods.set("agent.permissions", () => pending);
    daemon.methods.set("agent.permission.respond", () => null);
    daemon.methods.set("agent.get", () => agent("a1", "blocked"));
    agents.upsert(agent("a1", "running"), { skipSend: true });
    const item = (
      id: string,
      kind: TimelineItem["kind"],
      data: Json,
      done = false,
    ): TimelineItem => ({
      id,
      agent_id: "a1",
      index: 0,
      kind,
      data,
      done,
      created_at: 5,
    });
    timeline.upsert(item("u1", "user_message", { text: "hello" }, true), { skipSend: true });
    const c = client();
    await c.connect();
    const events: Json[] = [];
    c.on("agent_stream", (m) => events.push((m as unknown as { payload: Json }).payload));
    const requests: unknown[] = [];
    c.on("agent_permission_request", (m) => requests.push(m));
    const resolved: unknown[] = [];
    c.on("agent_permission_resolved", (m) => resolved.push(m));
    const sub = c.observeTimeline(["a1"]);
    await sub.ready;
    // The first open loads the latest page, then subscribes.
    expect(calls("agent.timeline.page")[0].params).toEqual({ id: "a1", limit: 200 });

    timeline.upsert(item("m1", "assistant_message", { text: "Hel" }));
    timeline.upsert(item("m1", "assistant_message", { text: "Hello there" }));
    timeline.upsert(
      item("p1", "permission", {
        request_id: "r1",
        title: "Run ls",
        options: [
          { id: "o-allow", name: "Allow", kind: "allow_once" },
          { id: "o-deny", name: "Deny", kind: "reject_once" },
        ],
      }),
    );
    // The daemon upserts the agent; the adapter refetches `agent.permissions`.
    pending.push({
      agent_id: "a1",
      request_id: "r1",
      title: "Run ls",
      options: [
        { id: "o-allow", name: "Allow", kind: "allow_once" },
        { id: "o-deny", name: "Deny", kind: "reject_once" },
      ],
      item_id: "p1",
      created_at: 5,
    });
    agents.upsert(agent("a1", "blocked"));
    await until(() => requests.length === 1);
    const timelineRows = events.filter((e) => (e.event as Json).type === "timeline");
    expect(timelineRows.map((e) => (e.event as { item: { text?: string } }).item.text)).toEqual([
      "hello",
      "Hel",
      "lo there",
    ]);
    const first = timelineRows[0].seq as number;
    expect(timelineRows.map((e) => e.seq)).toEqual([first, first + 1, first + 2]);

    const page = await c.fetchAgentTimeline("a1", { direction: "tail", limit: 50 });
    expect(page.entries.map((e) => (e.item as { text?: string }).text)).toEqual([
      "hello",
      "Hello there",
    ]);
    expect(page.agent?.pendingPermissions?.[0]?.id).toBe("r1");

    await c.respondToPermission("a1", "r1", { behavior: "allow" });
    expect(calls("agent.permission.respond")[0].params).toEqual({
      id: "a1",
      request_id: "r1",
      option_id: "o-allow",
    });
    // Answered: the item is done and the list is empty again.
    pending.length = 0;
    timeline.upsert(
      item("p1", "permission", { request_id: "r1", title: "Run ls", answer: "o-allow" }, true),
    );
    await until(() => resolved.length === 1);
    expect((await c.fetchAgent("a1"))?.agent.pendingPermissions).toEqual([]);
  });

  it("answers a question form with answers keyed by question text, and dismisses it", async () => {
    const timeline = new FakeCollection<TimelineItem>(daemon, "agent.timeline", { id: "a1" });
    daemon.methods.set("agent.timeline.page", () => ({ items: [], has_more: false }));
    const pending: Json[] = [];
    daemon.methods.set("agent.permissions", () => pending);
    daemon.methods.set("agent.permission.respond", () => null);
    agents.upsert(agent("a1", "running"), { skipSend: true });
    const c = client();
    await c.connect();
    const requests: { payload: { request: Record<string, unknown> } }[] = [];
    c.on("agent_permission_request", (m) => requests.push(m as never));
    const sub = c.observeTimeline(["a1"]);
    await sub.ready;
    const question = (id: string, requestId: string): TimelineItem => ({
      id,
      agent_id: "a1",
      index: 0,
      kind: "permission",
      data: {
        request_id: requestId,
        title: "AskUserQuestion",
        question: true,
        options: [
          { id: "submit", name: "Submit", kind: "allow_once" },
          { id: "dismiss", name: "Dismiss", kind: "reject_once" },
        ],
        detail: {
          type: "plain_text",
          label: "AskUserQuestion",
          questions: [
            {
              question: "Which path?",
              header: "Path",
              options: [{ label: "Narrow" }, { label: "Wide" }],
              multi_select: false,
              allow_other: true,
            },
            {
              question: "Which languages?",
              header: "Langs",
              options: [{ label: "Rust" }, { label: "Go" }],
              multi_select: true,
              allow_other: true,
            },
          ],
        },
      },
      done: false,
      created_at: 5,
    });
    timeline.upsert(question("p1", "r1"));
    timeline.upsert(question("p2", "r2"));
    // The daemon upserts the agent; the adapter refetches `agent.permissions`.
    for (const [item_id, request_id] of [
      ["p1", "r1"],
      ["p2", "r2"],
    ]) {
      pending.push({
        agent_id: "a1",
        request_id,
        title: "AskUserQuestion",
        options: [
          { id: "submit", name: "Submit", kind: "allow_once" },
          { id: "dismiss", name: "Dismiss", kind: "reject_once" },
        ],
        item_id,
        created_at: 5,
      });
    }
    agents.upsert(agent("a1", "blocked"));
    await until(() => requests.length === 2);
    expect(requests[0].payload.request.kind).toBe("question");

    // The form keys its answers by header and spreads the request input in.
    await c.respondToPermission("a1", "r1", {
      behavior: "allow",
      updatedInput: {
        ...(requests[0].payload.request.input as object),
        answers: { Path: "Wide", Langs: "Rust, Zig" },
      },
    });
    expect(calls("agent.permission.respond")[0].params).toEqual({
      id: "a1",
      request_id: "r1",
      option_id: "submit",
      answers: { "Which path?": "Wide", "Which languages?": "Rust, Zig" },
    });
    await c.respondToPermission("a1", "r2", { behavior: "deny", message: "Dismissed by user" });
    expect(calls("agent.permission.respond")[1].params).toEqual({
      id: "a1",
      request_id: "r2",
      option_id: "dismiss",
    });
    await expect(
      c.respondToPermission("a1", "r2", { behavior: "allow", updatedInput: { answers: {} } }),
    ).rejects.toThrow(/No answers/);
  });

  it("applies append deltas and resubscribes with since_rev when one does not fit", async () => {
    const timeline = new FakeCollection<TimelineItem>(daemon, "agent.timeline", { id: "a1" });
    daemon.methods.set("agent.timeline.page", () => ({ items: [], has_more: false }));
    daemon.methods.set("agent.permissions", () => []);
    agents.upsert(agent("a1", "running"), { skipSend: true });
    const c = client();
    await c.connect();
    const texts: string[] = [];
    c.on("agent_stream", (m) => {
      const event = (m as unknown as { payload: { event: { type: string; item?: Json } } }).payload
        .event;
      if (event.type === "timeline") texts.push(String(event.item?.text));
    });
    const sub = c.observeTimeline(["a1"]);
    await sub.ready;
    timeline.upsert({
      id: "m1",
      agent_id: "a1",
      index: 0,
      kind: "assistant_message",
      data: { text: "h\u00e9\u{1F600}" },
      done: false,
      created_at: 5,
      rev: 3,
    });
    // Offset counts UTF-16 units: "hé😀" is 4.
    daemon.publish(
      "agent.timeline",
      { id: "a1" },
      { op: "append", id: "m1", offset: 4, text: " ok" },
    );
    daemon.publish(
      "agent.timeline",
      { id: "a1" },
      { op: "append", id: "m1", offset: 7, text: "!", rev: 7 },
    );
    await until(() => texts.length === 3);
    expect(texts).toEqual(["h\u00e9\u{1F600}", " ok", "!"]);
    const page = await c.fetchAgentTimeline("a1", { direction: "tail", limit: 50 });
    expect(page.entries.map((e) => (e.item as { text?: string }).text)).toEqual([
      "h\u00e9\u{1F600} ok!",
    ]);

    const canceled: Json[] = [];
    c.on("agent_stream", (m) => {
      const event = (m as unknown as { payload: { event: Json } }).payload.event;
      if (event.type === "turn_canceled") canceled.push(event);
    });
    timeline.upsert({
      id: "e1",
      agent_id: "a1",
      index: 1,
      kind: "turn_end",
      data: { reason: "cancelled", cancelled_by: "phone" },
      done: true,
      created_at: 6,
    });
    await until(() => canceled.length === 1);
    expect(canceled[0].reason).toBe("cancelled by phone");
    // The turn's last row runs until turn_end, so the app times a cancelled turn to its end.
    const ended = await c.fetchAgentTimeline("a1", { direction: "tail", limit: 50 });
    expect(Date.parse(ended.entries.at(-1)!.timestamp)).toBeGreaterThanOrEqual(6);

    const subs = () => daemon.received.filter((m) => m.sub === "agent.timeline");
    const before = subs().length;
    daemon.publish(
      "agent.timeline",
      { id: "a1" },
      { op: "append", id: "m1", offset: 99, text: "x" },
    );
    await until(() => subs().length === before + 1);
    expect(subs().at(-1)?.params).toEqual({ id: "a1", since_rev: 7 });
  });

  it("pages older history with agent.timeline.page and resumes with since_rev", async () => {
    const all: TimelineItem[] = Array.from({ length: 5 }, (_, i) => ({
      id: `u${i}`,
      agent_id: "a1",
      index: i,
      kind: "user_message" as const,
      data: { text: `m${i}` },
      done: true,
      created_at: 5,
      rev: i + 1,
    }));
    const subParams: Json[] = [];
    daemon.topics.set("agent.timeline", {
      snapshot: (params) => {
        subParams.push(params);
        const since = (params.since_rev as number | undefined) ?? 0;
        return all.filter((t) => (t.rev ?? 0) > since);
      },
    });
    daemon.methods.set("agent.timeline.page", (p) => {
      const before = (p.before as number | undefined) ?? all.length;
      const limit = p.limit as number;
      const items = all.filter(indexBelow(before)).slice(-limit);
      return { items, has_more: (items[0]?.index ?? 0) > 0 };
    });
    agents.upsert(agent("a1", "idle"), { skipSend: true });
    const c = client();
    await c.connect();
    const tail = await c.fetchAgentTimeline("a1", { direction: "tail", limit: 2 });
    expect(tail.entries.map((e) => (e.item as { text: string }).text)).toEqual(["m3", "m4"]);
    expect(tail.hasOlder).toBe(true);
    expect(subParams.at(-1)).toEqual({ id: "a1", since_rev: 5 });
    const older = await c.fetchAgentTimeline("a1", {
      direction: "before",
      cursor: tail.startCursor ?? undefined,
      limit: 2,
    });
    expect(older.entries.map((e) => (e.item as { text: string }).text)).toEqual(["m1", "m2"]);
    expect(older.entries.at(-1)?.seqEnd).toBe((tail.startCursor?.seq ?? 0) - 1);
    const oldest = await c.fetchAgentTimeline("a1", {
      direction: "before",
      cursor: older.startCursor ?? undefined,
      limit: 10,
    });
    expect(oldest.entries.map((e) => (e.item as { text: string }).text)).toEqual(["m0"]);
    expect(oldest.hasOlder).toBe(false);
  });
});

describe("worktree setup", () => {
  const wt: Workspace = { ...workspace, id: "w2", kind: "worktree", path: "/wt/x", branch: "x" };
  const run = (status: WorkspaceSetup["status"]): WorkspaceSetup => ({
    workspace_id: "w2",
    status,
    started_at: 1,
    commands: [
      { command: "npm i", status: "succeeded", exit_code: 0, duration_ms: 40, log: "ok\n" },
      { command: "make", status, log: "boom\n", ...(status === "failed" ? { exit_code: 2 } : {}) },
      { command: "echo never", status: "pending", log: "" },
    ],
  });

  beforeEach(() => {
    daemon.methods.set("workspace.list", () => [workspace, wt]);
    const workspaces = new FakeCollection<Workspace>(daemon, "workspaces");
    for (const w of [workspace, wt]) workspaces.upsert(w, { skipSend: true });
  });

  it("turns on the setup features and puts setupStatus on workspace rows", async () => {
    setups.upsert({ id: "w2", status: "running" }, { skipSend: true });
    const c = client();
    await c.connect();
    const features = c.getLastServerInfoMessage()?.features;
    expect(features).toMatchObject({ workspaceSetupObservation: true, workspaceSetupRun: true });
    const listed = await c.fetchWorkspaces();
    const row = (id: string) => listed.entries.find((e) => e.id === id);
    expect(row("w2")?.setupStatus).toBe("running");
    expect(row("w1")?.setupStatus).toBeNull();

    // The setups mirror lives while a workspaces feed is open.
    const feed = c.observeWorkspaces({});
    const updates: Json[] = [];
    feed.subscribe({ snapshot: () => {}, update: (m) => updates.push(m as unknown as Json) });
    await feed.ready;
    setups.upsert({ id: "w2", status: "succeeded" });
    await until(() => updates.length === 1);
    expect(updates[0]).toMatchObject({
      payload: { kind: "upsert", workspace: { id: "w2", setupStatus: "completed" } },
    });
    await feed.release();
  });

  it("maps the setup topic to the panel snapshot and progress", async () => {
    daemon.topics.set("workspace.setup", { snapshot: () => run("running") });
    const c = client();
    await c.connect();
    await c.fetchWorkspaces();
    const sub = c.observeWorkspaceSetup("w2");
    const updates: Json[] = [];
    sub.subscribe({ snapshot: () => {}, update: (m) => updates.push(m as unknown as Json) });
    const first = await sub.ready;
    expect(first.snapshot).toEqual({
      status: "running",
      error: null,
      detail: {
        type: "worktree_setup",
        worktreePath: "/wt/x",
        branchName: "x",
        log: "ok\nboom\n",
        commands: [
          {
            index: 1,
            command: "npm i",
            cwd: "/wt/x",
            log: "ok\n",
            status: "completed",
            exitCode: 0,
            durationMs: 40,
          },
          {
            index: 2,
            command: "make",
            cwd: "/wt/x",
            log: "boom\n",
            status: "running",
            exitCode: null,
          },
        ],
      },
    });

    daemon.publish("workspace.setup", { workspace_id: "w2" }, run("failed"));
    await until(() => updates.length === 1);
    expect(updates[0]).toMatchObject({
      type: "workspace_setup_progress",
      payload: {
        workspaceId: "w2",
        status: "failed",
        detail: { commands: [{ index: 1 }, { index: 2, status: "failed", exitCode: 2 }] },
      },
    });
  });

  it("fetches status, null before any run, and reports refused runs as errors", async () => {
    let started = false;
    daemon.methods.set("workspace.setup.status", () => {
      if (!started) throw new FakeError("not_found", "no setup has run");
      return run("running");
    });
    daemon.methods.set("workspace.setup.run", (p) => {
      expect(p).toEqual({ workspace_id: "w2" });
      if (started) throw new FakeError("conflict", "setup is already running");
      started = true;
      return run("running");
    });
    const c = client();
    await c.connect();
    expect(await c.fetchWorkspaceSetupStatus("w2", "r1")).toEqual({
      requestId: "r1",
      workspaceId: "w2",
      snapshot: null,
    });
    expect(await c.runWorkspaceSetup("w2", "r2")).toEqual({
      requestId: "r2",
      workspaceId: "w2",
      started: true,
      error: null,
    });
    expect((await c.fetchWorkspaceSetupStatus("w2")).snapshot?.status).toBe("running");
    expect(await c.runWorkspaceSetup("w2", "r3")).toMatchObject({
      started: false,
      error: "setup is already running",
    });
  });
});

describe("terminals and uploads", () => {
  it("replays then streams binary output, and sends input as calls", async () => {
    daemon.topics.set("terminal.output", {
      binary: true,
      snapshot: (params) => {
        if (params.id !== "t1") throw new FakeError("not_found", "no terminal");
        return { cols: 80, rows: 24, replay: "$ " };
      },
    });
    daemon.methods.set("terminal.input", () => null);
    daemon.methods.set("terminal.resize", () => null);
    const c = client();
    await c.connect();
    const events: TerminalStreamEvent[] = [];
    const sub = c.observeTerminal("t1", (e) => events.push(e));
    const exits: Json[] = [];
    sub.subscribe({ snapshot: () => {}, update: (m) => exits.push(m as unknown as Json) });
    const ready = await sub.ready;
    expect(ready.slot).toBeGreaterThan(0);
    daemon.sendBinary("terminal.output", { id: "t1" }, new TextEncoder().encode("ls\r\n"));
    await until(() => events.some(isOutput));
    expect(events.map((e) => (e.type === "replay" ? e.replay.type : "output"))).toEqual([
      "begin",
      "data",
      "end",
      "output",
    ]);
    const out = events[3] as Extract<TerminalStreamEvent, { type: "output" }>;
    expect(new TextDecoder().decode(out.data)).toBe("ls\r\n");

    c.sendTerminalInput("t1", { type: "input", data: "pwd\r" });
    c.sendTerminalInput("t1", { type: "resize", rows: 30, cols: 100 });
    c.sendTerminalInput("t1", { type: "resize", rows: 31, cols: 100, intent: "update" });
    await until(() => calls("terminal.resize").length === 2);
    expect(calls("terminal.input")[0].params).toEqual({ id: "t1", data: "pwd\r" });
    const [claim, update] = calls("terminal.resize").map((m) => m.params as Json);
    expect(claim).toMatchObject({ id: "t1", cols: 100, rows: 30, intent: "claim" });
    expect(update).toMatchObject({ rows: 31, intent: "update" });
    expect(typeof claim.client).toBe("string");
    expect(update.client).toBe(claim.client);

    // A subscriber that fell behind gets resync: a fresh subscription replays the screen again.
    const before = events.length;
    daemon.resync("terminal.output", { id: "t1" });
    await until(() => events.length >= before + 3);
    expect(
      events.slice(before).map((e) => (e.type === "replay" ? e.replay.type : "output")),
    ).toEqual(["begin", "data", "end"]);

    daemon.close("terminal.output", { id: "t1" }, "not_found", "terminal exited");
    await until(() => exits.length === 1);
    expect(exits[0]).toEqual({ type: "terminal_stream_exit", payload: { terminalId: "t1" } });
  });

  it("honours terminal restore modes: live skips the first replay, size claims first", async () => {
    daemon.topics.set("terminal.output", {
      binary: true,
      snapshot: () => ({ cols: 80, rows: 24, replay: "$ " }),
    });
    daemon.methods.set("terminal.resize", () => null);
    const c = client();
    await c.connect();
    const kinds = (events: TerminalStreamEvent[]) =>
      events.map((e) => (e.type === "replay" ? e.replay.type : "output"));

    const visible: TerminalStreamEvent[] = [];
    const v = c.observeTerminal("t1", (e) => visible.push(e), {
      restore: { mode: "visible-snapshot", scrollbackLines: 1000, size: { rows: 40, cols: 120 } },
    });
    await v.ready;
    expect(kinds(visible)).toEqual(["begin", "data", "end"]);
    await until(() => calls("terminal.resize").length === 1);
    expect(calls("terminal.resize")[0].params).toMatchObject({
      id: "t1",
      rows: 40,
      cols: 120,
      intent: "claim",
    });

    const live: TerminalStreamEvent[] = [];
    const l = c.observeTerminal("t1", (e) => live.push(e), { restore: { mode: "live" } });
    await l.ready;
    expect(kinds(live)).toEqual(["begin", "end"]);
    // Bytes were lost on a resync: that replay carries the screen.
    daemon.resync("terminal.output", { id: "t1" });
    await until(() => live.length >= 5);
    expect(kinds(live).slice(2)).toEqual(["begin", "data", "end"]);
    expect(calls("terminal.resize")).toHaveLength(1);
  });

  it("uploads dictation audio on the allocated channel and ends with END", async () => {
    daemon.methods.set("dictation.start", () => ({ session: "d1", channel: 7 }));
    daemon.methods.set("dictation.finish", () => ({ text: "hello world" }));
    const c = client();
    await c.connect();
    await c.startDictationStream("x", "audio/webm");
    c.sendDictationStreamChunk("x", 0, Buffer.from("abc").toString("base64"), "audio/webm");
    c.sendDictationStreamChunk("x", 1, Buffer.from("def").toString("base64"), "audio/webm");
    const result = await c.finishDictationStream("x", 1);
    expect(result).toEqual({ dictationId: "x", text: "hello world" });
    await until(() => daemon.uploads.length === 3);
    expect(
      daemon.uploads.map((u) => [u.flags, u.channel, Buffer.from(u.payload).toString()]),
    ).toEqual([
      [0, 7, "abc"],
      [0, 7, "def"],
      [2, 7, ""],
    ]);
    expect(calls("dictation.start")[0].params).toEqual({ mime: "audio/webm" });
  });
});

describe("deflate", () => {
  beforeEach(() => {
    daemon.codecs = ["deflate"];
    daemon.topics.set("terminal.output", {
      binary: true,
      snapshot: () => ({ cols: 80, rows: 24, replay: "$ " }),
    });
  });

  it("decodes compressed control and terminal frames, per channel", async () => {
    const c = client();
    await c.connect();
    expect(daemon.negotiated).toEqual(["deflate"]);
    await until(() => c.getLastServerInfoMessage() !== null);
    expect(c.getLastServerInfoMessage()!.hostname).toBe("laptop");

    // Snapshots and deltas ride channel 0.
    agents.upsert(agent("a1"), { skipSend: true });
    const agentSub = c.observeAgents({});
    const updates: Json[] = [];
    agentSub.subscribe({ snapshot: () => {}, update: (m) => updates.push(m as unknown as Json) });
    expect((await agentSub.ready).entries.map((e) => e.agent.id)).toEqual(["a1"]);
    for (const id of ["a2", "a3"]) agents.upsert(agent(id, "running", 20));
    await until(() => updates.length === 2);
    expect(updates[1]).toMatchObject({ payload: { kind: "upsert", agent: { id: "a3" } } });

    // Terminal output: repeated chunks back-reference earlier frames on the channel.
    const events: TerminalStreamEvent[] = [];
    const sub = c.observeTerminal("t1", (e) => events.push(e));
    sub.subscribe({ snapshot: () => {}, update: () => {} });
    await sub.ready;
    const line = "   Compiling paseo-core v0.1.0 (/home/user/rust/crates/core)\r\n";
    const big = "x".repeat(200_000);
    for (const chunk of [line, line, big, line]) {
      daemon.sendBinary("terminal.output", { id: "t1" }, new TextEncoder().encode(chunk));
    }
    await until(() => events.filter(isOutput).length === 4);
    const seen: string[] = [];
    for (const e of events.filter(isOutput)) {
      if (e.type === "output") seen.push(new TextDecoder().decode(e.data));
    }
    expect(seen).toEqual([line, line, big, line]);

    // A resync opens a new subscription whose channel gets a fresh stream.
    const before = events.length;
    daemon.resync("terminal.output", { id: "t1" });
    await until(() => events.length >= before + 3);
    daemon.sendBinary("terminal.output", { id: "t1" }, new TextEncoder().encode("after\r\n"));
    await until(() => events.filter(isOutput).length === 5);
    const last = events.findLast(isOutput)!;
    expect(last.type === "output" && new TextDecoder().decode(last.data)).toBe("after\r\n");
    expect(c.getConnectionState().status).toBe("connected");
  });

  it("drops the socket on an undecodable frame and reconnects with fresh decoders", async () => {
    const c = client();
    await c.connect();
    const hellos = () => daemon.received.filter((m) => m.hello).length;
    // Flags compressed, channel 0, and a payload with an invalid deflate block type.
    daemon.sendRaw(new Uint8Array([1, 0, 0, 0xff, 0xff, 0xff, 0xff]));
    await until(() => hellos() === 2 && c.getConnectionState().status === "connected");
    expect(daemon.negotiated).toEqual(["deflate", "deflate"]);
    daemon.methods.set("host.info", () => ({ id: "host-a", name: "again" }));
    expect(await c.measureLatency({ timeoutMs: 2000 })).toBeGreaterThanOrEqual(0);
  });
});

describe("cluster", () => {
  it("routes a member's calls and subscriptions over the origin socket with host set", async () => {
    daemon.methods.set("host.list", () => [
      { id: "host-a", name: "laptop", reachable: true },
      { id: "host-b", name: "desktop", reachable: true },
    ]);
    daemon.methods.set("agent.cancel", () => null);
    const origin = client();
    await origin.connect();
    const directory = await origin.listHosts();
    expect(directory.hosts.map((h) => h.serverId)).toEqual(["host-b"]);

    const routed = client({
      transportFactory: createHostChannelTransport(origin, "host-b", "test", null),
    });
    await routed.connect();
    await routed.cancelAgent("a1");
    expect(calls("agent.cancel")[0].host).toBe("host-b");
    const sub = routed.observeAgents({});
    await sub.ready;
    expect(agentSubs().at(-1)?.host).toBe("host-b");
    // Closing the member client ends its subscriptions and leaves the origin connected.
    const wireId = agentSubs().at(-1)?.id;
    expect(typeof wireId).toBe("number");
    await routed.close();
    const unsubscribed = (m: Json) => m.unsub === wireId;
    await until(() => daemon.received.some(unsubscribed));
    expect(origin.isConnected).toBe(true);
  });
});

describe("git", () => {
  it("delivers a diff snapshot and refreshes on git.status deltas", async () => {
    let n = 0;
    daemon.methods.set("git.diff", () => {
      n += 1;
      return {
        files: [
          {
            path: "a.ts",
            status: "modified",
            additions: n,
            deletions: 0,
            binary: false,
            patch: "@@ -1,1 +1,2 @@\n x\n+y\n",
          },
        ],
      };
    });
    daemon.topics.set("git.status", { snapshot: () => ({ ahead: 0, behind: 0, files: [] }) });
    const c = client();
    await c.connect();
    const sub = c.observeDiff({
      cwd: "/repo",
      base: { kind: "rev", rev: "HEAD" },
      head: { kind: "worktree" },
    });
    const snaps: number[] = [];
    sub.subscribe({ snapshot: (s) => snaps.push(s.files[0].additions), update: () => {} });
    const first = await sub.ready;
    expect(first.phase).toBe("ready");
    expect(first.files[0].hunks).toHaveLength(1);
    // HEAD vs worktree is the plain working-tree diff, which keeps untracked files.
    expect(calls("git.diff")[0].params).toEqual({ workspace_id: "w1" });
    daemon.publish("git.status", { workspace_id: "w1" }, { ahead: 1, behind: 0, files: [] });
    await until(() => snaps.includes(2));
  });
});

describe("connection liveness", () => {
  it("reports a timed-out call with DAEMON_REQUEST_TIMEOUT", async () => {
    daemon.methods.set("file.read", () => new Promise(() => {}));
    const c = client();
    await c.connect();
    const err = await c.readFile("/repo", "a.txt", undefined, undefined, 50).catch((e) => e);
    expect(err.code).toBe("DAEMON_REQUEST_TIMEOUT");
  });

  it("measures latency and reconnects after the daemon closes the socket", async () => {
    const c = client();
    await c.connect();
    const rtt = await c.measureLatency({ timeoutMs: 1000 });
    expect(c.getLastLivenessRttMs()).toBe(rtt);
    const hellos = () => daemon.received.filter((m) => m.hello).length;
    expect(hellos()).toBe(1);
    // The Rust daemon closes a socket after 45s of silence; the client comes back.
    daemon.dropClients();
    await until(() => hellos() === 2 && c.getConnectionState().status === "connected");
  });

  it("drops a half-open socket when a liveness probe gets no answer, then reconnects", async () => {
    const conn = new Connection({
      url: daemon.url,
      token: daemon.token,
      transportFactory: createWebSocketTransportFactory(defaultWebSocketFactory),
      reconnect: { baseDelayMs: 10, maxDelayMs: 20 },
      liveness: { intervalMs: 20, timeoutMs: 50 },
    });
    try {
      await conn.connect();
      await until(() => conn.lastRttMs !== null);
      // The daemon stops answering, as a socket that died without a close would.
      let answer = false;
      daemon.methods.set("host.info", () => (answer ? { id: "host-a" } : new Promise(() => {})));
      const states: string[] = [];
      conn.onState((s) => states.push(s.status));
      await until(() => states.includes("disconnected"));
      answer = true;
      await until(() => conn.getState().status === "connected");
      expect(daemon.received.filter((m) => m.hello)).toHaveLength(2);
    } finally {
      conn.close();
    }
  });

  it("keeps probing after a probe the daemon answers with an error", async () => {
    let probes = 0;
    daemon.methods.set("host.info", () => {
      probes += 1;
      if (probes === 1) throw new FakeError("internal", "busy");
      return { id: "host-a" };
    });
    const conn = new Connection({
      url: daemon.url,
      token: daemon.token,
      transportFactory: createWebSocketTransportFactory(defaultWebSocketFactory),
      liveness: { intervalMs: 20, timeoutMs: 500 },
    });
    try {
      await conn.connect();
      await until(() => probes >= 3);
      expect(conn.getState().status).toBe("connected");
    } finally {
      conn.close();
    }
  });
});

describe("providers", () => {
  it("maps provider.list onto the snapshot, models, modes and agent modes", async () => {
    daemon.methods.set("provider.list", () => [
      {
        id: "claude",
        name: "Claude",
        available: true,
        models: [{ id: "opus", name: "Opus" }],
        modes: [
          { id: "default", name: "Default" },
          { id: "plan", name: "Plan" },
        ],
      },
      { id: "codex", name: "Codex", available: false, models: [], modes: [] },
    ]);
    agents.upsert({ ...agent("a1"), mode: "plan" }, { skipSend: true });
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage()?.features?.providersSnapshot === true);
    const snap = await c.getProvidersSnapshot();
    expect(snap.entries.map((e) => [e.provider, e.status])).toEqual([
      ["claude", "ready"],
      ["codex", "unavailable"],
    ]);
    expect((await c.listProviderModels("claude")).models).toEqual([
      { provider: "claude", id: "opus", label: "Opus" },
    ]);
    expect((await c.listProviderModes("claude")).modes.map((m) => m.id)).toEqual([
      "default",
      "plan",
    ]);
    expect((await c.listAvailableProviders()).providers).toEqual([
      { provider: "claude", available: true, error: null },
      { provider: "codex", available: false, error: null },
    ]);
    const listed = await c.fetchAgents();
    expect(listed.entries[0].agent.availableModes?.map((m) => m.id)).toEqual(["default", "plan"]);
    // provider.list is cached until a refresh.
    expect(calls("provider.list")).toHaveLength(1);
    await c.refreshProvidersSnapshot();
    expect(calls("provider.list")).toHaveLength(2);
  });
});

describe("files", () => {
  it("lists, reads and searches files relative to the workspace", async () => {
    daemon.methods.set("file.list", () => [
      { name: "src", path: "src", kind: "dir", size: 0 },
      { name: "a.png", path: "src/a.png", kind: "file", size: 3 },
    ]);
    daemon.methods.set("file.read", (p) =>
      p.path === "src/a.png"
        ? { base64: "AAEC", size: 3, binary: true }
        : { text: "hello", size: 5, binary: false },
    );
    daemon.methods.set("file.search", () => ["src/a.png"]);
    daemon.methods.set("fs.suggest", () => [{ path: "/home/me/code", name: "code", git: true }]);
    const c = client();
    await c.connect();
    const dir = await c.listDirectory("/repo", ".");
    expect(calls("file.list")[0].params).toEqual({ workspace_id: "w1" });
    expect(dir.entries.map((e) => [e.path, e.kind])).toEqual([
      ["src", "directory"],
      ["src/a.png", "file"],
    ]);
    await c.listDirectory("/repo", "./src");
    expect(calls("file.list")[1].params).toEqual({ workspace_id: "w1", path: "src" });

    const text = await c.readFile("/repo", "README.md");
    expect([text.kind, text.mime, new TextDecoder().decode(text.bytes)]).toEqual([
      "text",
      "text/plain",
      "hello",
    ]);
    const image = await c.readFile("/repo", "src/a.png");
    expect([image.kind, image.mime, [...image.bytes]]).toEqual(["image", "image/png", [0, 1, 2]]);

    const inWorkspace = await c.getDirectorySuggestions({ query: "a", cwd: "/repo" });
    expect(inWorkspace.entries).toEqual([{ path: "src/a.png", kind: "file" }]);
    const dirs = await c.getDirectorySuggestions({ query: "co" });
    expect(dirs.directories).toEqual(["/home/me/code"]);
    expect(calls("fs.suggest")[0].params).toEqual({ query: "co" });
  });
});

describe("scripts", () => {
  it("lists, starts and stops scripts and pushes status when a script terminal changes", async () => {
    let running: string | undefined;
    daemon.methods.set("script.list", () => [
      { name: "dev", command: "npm run dev", ...(running ? { terminal_id: running } : {}) },
    ]);
    const term = (isRunning: boolean) => ({
      id: "t1",
      workspace_id: "w1",
      title: "dev",
      cols: 80,
      rows: 24,
      running: isRunning,
      script: "dev",
      created_at: 1,
      ...(isRunning ? {} : { exit_code: 1 }),
    });
    daemon.methods.set("script.start", () => {
      running = "t1";
      return term(true);
    });
    daemon.methods.set("script.stop", () => {
      running = undefined;
      return term(false);
    });
    const c = client();
    await c.connect();
    const statuses: Json[] = [];
    c.on("script_status_update", (m) => statuses.push(m.payload as unknown as Json));
    const feed = c.observeEvents([]);
    await feed.ready;

    expect((await c.listWorkspaceScripts("w1")).scripts?.[0]).toMatchObject({
      scriptName: "dev",
      lifecycle: "stopped",
    });
    const started = await c.startWorkspaceScriptWithStatus("w1", "dev");
    expect(started.script).toMatchObject({ lifecycle: "running", terminalId: "t1" });
    expect(calls("script.start")[0].params).toEqual({ workspace_id: "w1", name: "dev" });

    terminals.upsert(term(true));
    await until(() => statuses.length === 1);
    expect(statuses[0]).toMatchObject({ workspaceId: "w1", scripts: [{ lifecycle: "running" }] });

    await c.stopWorkspaceScript("w1", "dev");
    terminals.upsert(term(false));
    await until(() => statuses.length === 2);
    expect(statuses[1]).toMatchObject({ scripts: [{ lifecycle: "stopped", exitCode: 1 }] });
  });
});

describe("agent actions", () => {
  it("maps refresh, rename, delete, close and history onto agent and terminal calls", async () => {
    const archived = { ...agent("a2"), archived: true, title: "old work", updated_at: 20 };
    agents.upsert(agent("a1"), { skipSend: true });
    agents.upsert(archived, { skipSend: true });
    for (const m of ["agent.unarchive", "agent.rename", "agent.delete", "agent.archive"])
      daemon.methods.set(m, (p) => ({ ...agent(p.id as string), updated_at: 50 }));
    daemon.methods.set("terminal.remove", (p) => {
      if (p.id === "gone") throw new FakeError("not_found", "no terminal");
      return { ok: true };
    });
    const c = client();
    await c.connect();

    const history = await c.fetchAgentHistory({ page: { limit: 200 } });
    expect(history.entries.map((e) => e.agent.id)).toEqual(["a2", "a1"]);
    expect(history.pageInfo.hasMore).toBe(false);
    const found = await c.fetchAgentHistory({ search: "OLD" });
    expect(found.entries.map((e) => e.agent.id)).toEqual(["a2"]);

    await c.refreshAgent("a1");
    await c.refreshAgent("a2");
    expect(calls("agent.unarchive").map((m) => m.params)).toEqual([{ id: "a2" }]);

    await c.updateAgent("a1", { name: "Renamed" });
    expect(calls("agent.rename")[0].params).toEqual({ id: "a1", title: "Renamed" });
    await c.deleteAgent("a2");
    expect(calls("agent.delete")[0].params).toEqual({ id: "a2" });

    const closed = await c.closeItems({ agentIds: ["a1"], terminalIds: ["t1", "gone"] });
    expect(calls("agent.archive")[0].params).toEqual({ id: "a1" });
    expect(closed.agents.map((a) => a.agentId)).toEqual(["a1"]);
    expect(closed.terminals).toEqual([
      { terminalId: "t1", success: true },
      { terminalId: "gone", success: false },
    ]);
  });
});

describe("terminal activity and capture", () => {
  it("shows terminal_waiting attention as terminal activity", async () => {
    terminals.upsert(
      {
        id: "t1",
        workspace_id: "w1",
        title: "sh",
        cols: 80,
        rows: 24,
        running: true,
        created_at: 1,
      },
      { skipSend: true },
    );
    const c = client();
    await c.connect();
    const sub = c.observeTerminals({ workspaceId: "w1" });
    const updates: { payload: { terminals: { id: string; activity?: unknown }[] } }[] = [];
    sub.subscribe({ snapshot: () => {}, update: (m) => updates.push(m as never) });
    const first = await sub.ready;
    expect(first.terminals[0].activity).toBeNull();
    attention.upsert({
      id: "at1",
      kind: "terminal_waiting",
      target: "t1",
      workspace_id: "w1",
      title: "sh",
      created_at: 1000,
      reason: "finished",
    });
    await until(() => updates.length === 1);
    expect(updates[0].payload.terminals[0].activity).toEqual({
      state: "attention",
      attentionReason: "finished",
      changedAt: 1000,
    });
    attention.remove("at1");
    await until(() => updates.length === 2);
    expect(updates[1].payload.terminals[0].activity).toBeNull();
  });

  it("shows a terminal_waiting reason of needs_input as needs input", async () => {
    terminals.upsert(
      {
        id: "t1",
        workspace_id: "w1",
        title: "sh",
        cols: 80,
        rows: 24,
        running: true,
        created_at: 1,
      },
      { skipSend: true },
    );
    attention.upsert(
      {
        id: "at1",
        kind: "terminal_waiting",
        target: "t1",
        workspace_id: "w1",
        title: "sh",
        created_at: 1000,
        reason: "needs_input",
      },
      { skipSend: true },
    );
    const c = client();
    await c.connect();
    const sub = c.observeTerminals({ workspaceId: "w1" });
    sub.subscribe({ snapshot: () => {}, update: () => {} });
    expect((await sub.ready).terminals[0].activity).toEqual({
      state: "attention",
      attentionReason: "needs_input",
      changedAt: 1000,
    });
  });

  it("maps shell-integration activity onto terminal activity", async () => {
    const base: Terminal = {
      id: "t1",
      workspace_id: "w1",
      title: "sh",
      cols: 80,
      rows: 24,
      running: true,
      created_at: 1,
      activity: "running",
    };
    terminals.upsert(base, { skipSend: true });
    const c = client();
    await c.connect();
    const sub = c.observeTerminals({ workspaceId: "w1" });
    const updates: { payload: { terminals: { activity?: unknown }[] } }[] = [];
    sub.subscribe({ snapshot: () => {}, update: (m) => updates.push(m as never) });
    expect((await sub.ready).terminals[0].activity).toEqual({ state: "working", changedAt: 1 });
    terminals.upsert({ ...base, activity: "needs_input" });
    await until(() => updates.length === 1);
    expect(updates[0].payload.terminals[0].activity).toEqual({
      state: "attention",
      attentionReason: "needs_input",
      changedAt: 1,
    });
    terminals.upsert({ ...base, activity: "idle", last_exit_code: 0 });
    await until(() => updates.length === 2);
    expect(updates[1].payload.terminals[0].activity).toEqual({ state: "idle", changedAt: 1 });
  });

  it("passes the capture range and strip_ansi to the daemon", async () => {
    daemon.methods.set("terminal.capture", (p) => ({
      text: "",
      cols: 80,
      rows: 2,
      cursor: { row: 0, col: 0 },
      lines: p.strip_ansi === false ? ["\u001b[1mb\u001b[m"] : ["b", "c"],
      total_lines: 4,
    }));
    const c = client();
    await c.connect();
    const plain = await c.captureTerminal("t1", { start: 1, end: 2 });
    expect(plain).toMatchObject({ terminalId: "t1", lines: ["b", "c"], totalLines: 4 });
    expect(calls("terminal.capture")[0].params).toEqual({
      id: "t1",
      start: 1,
      end: 2,
      strip_ansi: true,
    });
    const formatted = await c.captureTerminal("t1", { start: -3, end: 1, stripAnsi: false });
    expect(formatted.lines).toEqual(["\u001b[1mb\u001b[m"]);
    expect(calls("terminal.capture")[1].params).toEqual({
      id: "t1",
      start: -3,
      end: 1,
      strip_ansi: false,
    });
  });
});

describe("git branches", () => {
  it("switches branches and merges local and remote branch suggestions", async () => {
    daemon.methods.set("git.checkout", () => ({ ok: true }));
    daemon.methods.set("git.branches", () => ({
      current: "main",
      local: ["main", "feat"],
      remote: ["origin/HEAD", "origin/main", "origin/other"],
      dates: { main: 1_000_000, feat: 3_000_000, "origin/main": 2_000_000, "origin/other": 500 },
    }));
    const c = client();
    await c.connect();
    const switched = await c.checkoutSwitchBranch("/repo", "feat");
    expect(switched).toMatchObject({ branch: "feat", source: "local" });
    expect(calls("git.checkout")[0].params).toMatchObject({ workspace_id: "w1", branch: "feat" });
    const all = await c.getBranchSuggestions({ cwd: "/repo" });
    // Newest first by the newest of a branch's local and remote tips, in unix seconds.
    expect(all.branches).toEqual(["feat", "main", "other"]);
    expect(all.branchDetails.find((b) => b.name === "main")).toMatchObject({
      committerDate: 2000,
      hasLocal: true,
      hasRemote: true,
    });
    expect(all.branchDetails.find((b) => b.name === "other")).toMatchObject({
      hasLocal: false,
      hasRemote: true,
    });
    expect((await c.getBranchSuggestions({ cwd: "/repo", query: "fe" })).branches).toEqual([
      "feat",
    ]);
  });
});

describe("app flows", () => {
  it("adds a project and lists projects without workspaces as emptyProjects", async () => {
    const other: Project = { id: "p2", path: "/other", name: "", git: false, created_at: 2 };
    daemon.methods.set("project.open", (p) => {
      if (p.path === "/missing") throw new FakeError("not_found", "no such directory");
      return { project: other };
    });
    const c = client();
    await c.connect();
    const added = await c.addProject("/other");
    expect(added.error).toBeNull();
    expect(added.project).toMatchObject({
      projectId: "p2",
      projectDisplayName: "other",
      projectKind: "directory",
    });
    const missing = await c.addProject("/missing");
    expect(missing).toMatchObject({
      project: null,
      error: "no such directory",
      errorCode: "directory_not_found",
    });

    new FakeCollection<Project>(daemon, "projects").upsert(other);
    const listed = await c.fetchWorkspaces();
    expect(listed.entries.map((e) => e.id)).toEqual(["w1"]);
    expect(listed.emptyProjects?.map((p) => p.projectId)).toEqual(["p2"]);
  });

  it("streams creation snapshots so the app can navigate to a new workspace", async () => {
    const wt: Workspace = {
      ...workspace,
      id: "w2",
      kind: "worktree",
      path: "/wt/x",
      branch: "x",
      title: "x",
    };
    daemon.methods.set("workspace.create", () => wt);
    daemon.methods.set("agent.create", () => ({ ...agent("a1"), workspace_id: "w2" }));
    const c = client();
    await c.connect();
    const events: {
      kind: string;
      phase: string;
      revision: number;
      workspaceId: string | null;
      agentId: string | null;
    }[] = [];
    const created = await c.createWorkspace({
      source: {
        kind: "worktree",
        action: "branch-off",
        projectId: "p1",
        branchName: "x",
        baseBranch: "main",
      },
      idempotencyKey: "op-ws",
      agent: { provider: "claude", initialPrompt: "hi" },
      onEvent: (e) => events.push(e),
    } as Parameters<DaemonClient["createWorkspace"]>[0]);
    expect(created.workspace?.id).toBe("w2");
    expect(calls("workspace.create")[0].params).toEqual({
      project_id: "p1",
      branch: "x",
      base: "main",
      op: "op-ws",
    });
    expect(events.map((e) => [e.kind, e.phase, e.revision, e.workspaceId, e.agentId])).toEqual([
      ["workspace", "workspace_ready", 1, "w2", null],
      ["workspace", "completed", 2, "w2", "a1"],
    ]);

    const agentEvents: { kind: string; phase: string; agentId: string | null }[] = [];
    await c.createAgent({
      cwd: "/repo",
      provider: "claude",
      onEvent: (e) => agentEvents.push(e),
    } as Parameters<DaemonClient["createAgent"]>[0]);
    expect(agentEvents.map((e) => [e.kind, e.phase, e.agentId])).toEqual([
      ["agent", "completed", "a1"],
    ]);
  });

  it("reports a failed agent stage and rethrows", async () => {
    const wt: Workspace = { ...workspace, id: "w2", kind: "worktree", path: "/wt/x" };
    daemon.methods.set("workspace.create", () => wt);
    daemon.methods.set("agent.create", () => {
      throw new FakeError("bad_request", "no provider");
    });
    const c = client();
    await c.connect();
    const phases: string[] = [];
    const err = await c
      .createWorkspace({
        source: { kind: "worktree", action: "branch-off", projectId: "p1" },
        agent: { provider: "nope" },
        onEvent: (e: { phase: string }) => phases.push(e.phase),
      } as Parameters<DaemonClient["createWorkspace"]>[0])
      .catch((e) => e);
    expect(err).toBeInstanceOf(DaemonRpcError);
    expect(phases).toEqual(["workspace_ready", "failed"]);
  });

  it("lists a directory as the listing itself and throws when it cannot", async () => {
    daemon.methods.set("file.list", (p) => {
      if (p.path === "gone") throw new FakeError("not_found", "no such directory");
      return [{ name: "a.ts", path: "a.ts", kind: "file", size: 1, mtime: 86_400_000 }];
    });
    const c = client();
    await c.connect();
    const dir = await c.listDirectory("/repo", ".");
    expect(dir).toEqual({
      path: ".",
      entries: [
        {
          name: "a.ts",
          path: "a.ts",
          kind: "file",
          size: 1,
          modifiedAt: "1970-01-02T00:00:00.000Z",
        },
      ],
    });
    await expect(c.listDirectory("/repo", "gone")).rejects.toThrow("no such directory");
  });

  it("compares a worktree against its base branch when it has no upstream", async () => {
    const wt: Workspace = {
      ...workspace,
      id: "w2",
      kind: "worktree",
      path: "/wt/x",
      branch: "x",
      base: "develop",
    };
    daemon.methods.set("workspace.list", () => [workspace, wt]);
    new FakeCollection<Workspace>(daemon, "workspaces").upsert(wt);
    daemon.methods.set("git.status", () => ({ branch: "x", ahead: 0, behind: 0, files: [] }));
    const c = client();
    await c.connect();
    await c.fetchWorkspaces();
    const status = await c.getCheckoutStatus("/wt/x");
    expect(status).toMatchObject({
      isPaseoOwnedWorktree: true,
      baseRef: "develop",
      comparisonBaseRef: "develop",
    });
    const main = await c.getCheckoutStatus("/repo");
    expect(main).toMatchObject({ comparisonBaseRef: null });
  });

  it("diffs All changes from the merge-base in one call", async () => {
    daemon.methods.set("git.diff", () => {
      const tracked = {
        path: "a.ts",
        status: "modified",
        additions: 1,
        deletions: 0,
        binary: false,
        patch: "",
      };
      const untracked = {
        path: "new.ts",
        status: "untracked",
        additions: 0,
        deletions: 0,
        binary: false,
        patch: "",
      };
      return { files: [tracked, untracked] };
    });
    daemon.topics.set("git.status", { snapshot: () => ({ ahead: 0, behind: 0, files: [] }) });
    const c = client();
    await c.connect();
    const diff = await c.readDiff({
      cwd: "/repo",
      base: { kind: "rev", rev: "main" },
      head: { kind: "worktree" },
      mergeBase: true,
    });
    expect(diff.files.map((f) => f.path)).toEqual(["a.ts", "new.ts"]);
    expect(calls("git.diff").map((m) => m.params)).toEqual([
      { workspace_id: "w1", base: "main", merge_base: true },
    ]);
  });
});

describe("v1 mappings", () => {
  const worktree: Workspace = {
    ...workspace,
    id: "w2",
    kind: "worktree",
    path: "/wt/x",
    branch: "x",
    title: "x",
    base: "main",
  };

  it("maps the daemon's agent capability names onto the app's flags", () => {
    const bare = toAgentSnapshot(agent("a1")).capabilities;
    expect(bare).toMatchObject({
      supportsSessionPersistence: false,
      supportsDynamicModes: false,
      supportsMcpServers: true,
      supportsRewindConversation: false,
      supportsRewindFiles: false,
      supportsRewindBoth: false,
    });
    const started = toAgentSnapshot({
      ...agent("a2"),
      session_id: "s1",
      capabilities: ["set_option", "set_mode", "set_model"],
    }).capabilities;
    expect(started).toMatchObject({
      supportsSessionPersistence: true,
      supportsDynamicModes: true,
      supportsMcpServers: true,
      supportsRewindConversation: false,
    });
    // `rewind` has no adapter method behind it, so the app must not offer it.
    const rewind = toAgentSnapshot({ ...agent("a3"), capabilities: ["rewind"] }).capabilities;
    expect(rewind.supportsRewindConversation).toBe(false);
  });

  it("turns on the feature flags for what the adapter maps", async () => {
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage() !== null);
    expect(c.getLastServerInfoMessage()!.features).toMatchObject({
      "terminal-input-mode-replay": true,
      workspaceFileEditing: true,
      fileByteWrites: true,
      fsEntryOps: true,
      fsEntryDuplicate: true,
      checkoutRefresh: true,
      checkoutDiscardChanges: true,
      projectRemove: true,
      projectGithubClone: true,
      skillManagement: true,
    });
    const features = c.getLastServerInfoMessage()!.features as Record<string, unknown>;
    expect(features["terminal-size-ownership"]).toBe(true);
    expect(features["terminal-grapheme-widths"]).toBeUndefined();
  });

  it("maps refresh, discard and both merges onto git.fetch, git.discard and git.merge", async () => {
    daemon.methods.set("workspace.list", () => [workspace, worktree]);
    const wss = new FakeCollection<Workspace>(daemon, "workspaces");
    wss.upsert(workspace);
    wss.upsert(worktree);
    daemon.methods.set("git.fetch", () => ({ output: "" }));
    daemon.methods.set("git.discard", () => ({ ok: true }));
    daemon.methods.set("git.merge", (p) => {
      if (p.branch === "boom") throw new FakeError("conflict", "merge in progress");
      return { output: "" };
    });
    const c = client();
    await c.connect();
    await c.fetchWorkspaces();

    expect(await c.checkoutRefresh("/wt/x")).toMatchObject({ success: true, error: null });
    expect(calls("git.fetch")[0].params).toEqual({ workspace_id: "w2" });

    const discarded = await c.checkoutDiscardChanges("/wt/x", { paths: ["a.ts", "/wt/x/b/c.ts"] });
    expect(discarded).toMatchObject({ cwd: "/wt/x", success: true });
    expect(calls("git.discard")[0].params).toEqual({
      workspace_id: "w2",
      paths: ["a.ts", "b/c.ts"],
    });

    // The worktree's branch goes into the workspace that has the base checked out.
    const merged = await c.checkoutMerge("/wt/x", { baseRef: "main", strategy: "merge" });
    expect(merged).toMatchObject({ success: true, error: null });
    expect(calls("git.merge")[0].params).toEqual({ workspace_id: "w1", branch: "x" });

    await c.checkoutMergeFromBase("/wt/x", {});
    expect(calls("git.merge")[1].params).toEqual({ workspace_id: "w2", branch: "main" });

    const squashed = await c.checkoutMerge("/wt/x", { baseRef: "main", strategy: "squash" });
    expect(squashed).toMatchObject({ success: true, error: null });
    expect(calls("git.merge")[2].params).toEqual({ workspace_id: "w1", branch: "x", squash: true });

    const failed = await c.checkoutMergeFromBase("/wt/x", { baseRef: "boom" });
    expect(failed).toMatchObject({ success: false, error: { message: "merge in progress" } });
    const noBase = await c.checkoutMerge("/wt/x", { baseRef: "release" });
    expect(noBase.error?.message).toMatch(/release/);
  });

  it("follows a file on fs.file and reports its deletion as missing", async () => {
    const params = { workspace_id: "w1", path: "a.ts" };
    daemon.topics.set("fs.file", {
      snapshot: () => ({ text: "one", size: 3, binary: false, mtime: 86_400_000 }),
    });
    const c = client();
    await c.connect();
    const updates: unknown[] = [];
    const sub = await c.subscribeFile({ cwd: "/repo", path: "a.ts" }, (v) => updates.push(v));
    expect(sub.initial).toEqual({
      status: "ready",
      cwd: "/repo",
      path: "a.ts",
      size: 3,
      modifiedAt: "1970-01-02T00:00:00.000Z",
      kind: "text",
      mimeType: "text/plain",
    });
    daemon.publish("fs.file", params, { text: "two!", size: 4, binary: false, mtime: 0 });
    await until(() => updates.length === 1);
    expect(updates[0]).toMatchObject({ status: "ready", size: 4 });
    daemon.close("fs.file", params, "not_found", "deleted");
    await until(() => updates.length === 2);
    expect(updates[1]).toEqual({ status: "missing", cwd: "/repo", path: "a.ts" });
    await sub.unsubscribe();

    const img = c.observeFile({ cwd: "/repo", path: "logo.png" });
    daemon.topics.set("fs.file", { snapshot: () => ({ base64: "", size: 0, binary: true }) });
    expect((await img.ready).initial).toMatchObject({ kind: "image", mimeType: "image/png" });
    await img.release();
  });

  it("writes a file when its mtime still matches, and reports a conflict when not", async () => {
    let mtime = 86_400_000;
    let exists = true;
    daemon.methods.set("file.list", (p) => {
      expect(p.path).toBe("src");
      return [{ name: "a.ts", path: "src/a.ts", kind: "file", size: 3, mtime }];
    });
    // The daemon checks if_mtime under its lock; a mismatch is `conflict` with the current version.
    daemon.methods.set("file.write", (p) => {
      if (!exists) throw new FakeError("conflict", "file changed", { missing: true });
      if (p.if_mtime !== mtime) throw new FakeError("conflict", "file changed", { mtime, size: 3 });
      mtime += 1000;
      return { path: "src/a.ts", size: 5 };
    });
    const c = client();
    await c.connect();
    const written = await c.writeFile({
      cwd: "/repo",
      path: "src/a.ts",
      content: "hello",
      expectedModifiedAt: "1970-01-02T00:00:00.000Z",
    });
    expect(written).toEqual({ status: "written", modifiedAt: "1970-01-02T00:00:01.000Z", size: 3 });
    expect(calls("file.write")[0].params).toEqual({
      workspace_id: "w1",
      path: "src/a.ts",
      if_mtime: 86_400_000,
      text: "hello",
    });

    await c.writeFile({
      cwd: "/repo",
      path: "src/a.ts",
      content: "AAEC",
      contentEncoding: "base64",
      expectedModifiedAt: "1970-01-02T00:00:01.000Z",
    });
    expect(calls("file.write")[1].params).toMatchObject({ base64: "AAEC" });

    const stale = await c.writeFile({
      cwd: "/repo",
      path: "src/a.ts",
      content: "x",
      expectedModifiedAt: "1970-01-02T00:00:00.000Z",
    });
    expect(stale).toMatchObject({
      status: "conflict",
      version: { status: "ready", size: 3, modifiedAt: "1970-01-02T00:00:02.000Z" },
    });

    exists = false;
    const gone = await c.writeFile({
      cwd: "/repo",
      path: "src/a.ts",
      content: "x",
      expectedModifiedAt: "1970-01-02T00:00:02.000Z",
    });
    expect(gone).toEqual({
      status: "conflict",
      version: { status: "missing", cwd: "/repo", path: "src/a.ts" },
    });

    daemon.methods.set("file.write", () => {
      throw new FakeError("forbidden", "read-only");
    });
    const denied = await c.writeFile({
      cwd: "/repo",
      path: "src/a.ts",
      content: "x",
      expectedModifiedAt: "1970-01-02T00:00:02.000Z",
    });
    expect(denied).toEqual({ status: "error", error: "read-only" });
  });

  it("writes over 5 MiB through file.upload, ending with END", async () => {
    daemon.methods.set("file.list", () => [
      { name: "big.txt", path: "big.txt", kind: "file", size: 1, mtime: 0 },
    ]);
    daemon.methods.set("file.upload", () => ({ upload: "u1", channel: 9 }));
    daemon.methods.set("file.upload.finish", () => ({ path: "big.txt", size: 0 }));
    const c = client();
    await c.connect();
    const content = "x".repeat(5 * 1024 * 1024 + 1);
    const r = await c.writeFile({
      cwd: "/repo",
      path: "big.txt",
      content,
      expectedModifiedAt: "1970-01-01T00:00:00.000Z",
    });
    expect(r.status).toBe("written");
    expect(calls("file.upload")[0].params).toEqual({
      workspace_id: "w1",
      path: "big.txt",
      overwrite: true,
      if_mtime: 0,
      size: content.length,
    });
    expect(calls("file.upload.finish")[0].params).toEqual({ upload: "u1" });
    const sent = daemon.uploads.filter((u) => u.channel === 9);
    expect(sent.reduce((n, u) => n + u.payload.length, 0)).toBe(content.length);
    expect(sent.at(-1)).toMatchObject({ flags: FRAME_END, payload: new Uint8Array(0) });
    expect(sent.slice(0, -1).every((u) => u.flags === 0)).toBe(true);
    expect(calls("file.write")).toHaveLength(0);
  });

  it("maps explorer create, rename, duplicate and delete onto fs.entry.*", async () => {
    const entry = (path: string) => ({ name: path, path, kind: "file", size: 0, mtime: 0 });
    daemon.methods.set("fs.entry.create", (p) => entry(p.path as string));
    daemon.methods.set("fs.entry.rename", (p) => entry(p.to as string));
    daemon.methods.set("fs.entry.duplicate", () => entry("src/a copy.ts"));
    daemon.methods.set("fs.entry.delete", (p) => {
      if (p.path === "nope") throw new FakeError("not_found", "no such file");
      return { ok: true };
    });
    const c = client();
    await c.connect();
    const created = await c.createFileEntry({
      cwd: "/repo",
      parentPath: "src",
      name: "lib",
      kind: "directory",
    });
    expect(created).toMatchObject({ parentPath: "src", path: "src/lib", success: true });
    expect(calls("fs.entry.create")[0].params).toEqual({
      workspace_id: "w1",
      path: "src/lib",
      kind: "dir",
    });
    const atRoot = await c.createFileEntry({
      cwd: "/repo",
      parentPath: ".",
      name: "n",
      kind: "file",
    });
    expect(atRoot.path).toBe("n");

    const renamed = await c.renameFileEntry({ cwd: "/repo", path: "src/a.ts", name: "b.ts" });
    expect(renamed).toMatchObject({ renamedPath: "src/b.ts", success: true });
    expect(calls("fs.entry.rename")[0].params).toMatchObject({ path: "src/a.ts", to: "src/b.ts" });

    const dup = await c.duplicateFileEntry({ cwd: "/repo", path: "src/a.ts" });
    expect(dup).toMatchObject({ duplicatedPath: "src/a copy.ts", success: true });

    expect(await c.deleteFileEntry({ cwd: "/repo", path: "src/a.ts" })).toMatchObject({
      success: true,
      error: null,
    });
    expect(await c.deleteFileEntry({ cwd: "/repo", path: "nope" })).toMatchObject({
      success: false,
      error: "no such file",
    });
  });

  it("reads past 5 MiB with file.download and hands out a download token", async () => {
    daemon.methods.set("file.read", () => {
      throw new FakeError("bad_request", "file is larger than 5 MiB");
    });
    const parts = ["AAEC", "AwQ="]; // [0,1,2] then [3,4]
    daemon.methods.set("file.download", (p) => {
      const i = p.offset === 0 ? 0 : 1;
      return { base64: parts[i], offset: p.offset, size: 5, eof: i === 1 };
    });
    daemon.methods.set("file.list", () => [
      { name: "big.bin", path: "big.bin", kind: "file", size: 5, mtime: 0 },
    ]);
    const c = client();
    await c.connect();
    const r = await c.readFile("/repo", "big.bin");
    expect([...r.bytes]).toEqual([0, 1, 2, 3, 4]);
    expect(r).toMatchObject({ size: 5, kind: "binary", mime: "application/octet-stream" });
    expect(calls("file.download").map((m) => m.params)).toEqual([
      { workspace_id: "w1", path: "big.bin", offset: 0 },
      { workspace_id: "w1", path: "big.bin", offset: 3 },
    ]);

    daemon.methods.set("file.download_token", (p) => {
      if (p.path !== "big.bin") throw new FakeError("not_found", "no such file");
      return {
        token: "tok1",
        url: "/api/files/download?token=tok1",
        path: "big.bin",
        file_name: "big.bin",
        mime_type: "application/octet-stream",
        size: 5,
        expires_at: 1,
      };
    });
    const token = await c.requestDownloadToken("/repo", "big.bin");
    expect(token).toMatchObject({ token: "tok1", fileName: "big.bin", size: 5, error: null });
    expect(calls("file.download_token")[0].params).toEqual({ workspace_id: "w1", path: "big.bin" });
    const missing = await c.requestDownloadToken("/repo", "gone.bin");
    expect(missing).toMatchObject({ token: null, error: "no such file" });
  });

  it("stages attachment uploads with file.upload and no workspace", async () => {
    daemon.methods.set("file.upload", () => ({ upload: "u7", channel: 11 }));
    daemon.methods.set("file.upload.finish", () => ({
      path: "/home/u/.paseo-rs/uploads/u7/x.png",
      size: 3,
    }));
    const c = client();
    await c.connect();
    const upload = await c.uploadFile({
      fileName: "x.png",
      mimeType: "image/png",
      bytes: new Uint8Array([1, 2, 3]),
    });
    expect(calls("file.upload")[0].params).toEqual({ path: "x.png", size: 3 });
    expect(upload).toMatchObject({
      file: {
        type: "uploaded_file",
        id: "u7",
        fileName: "x.png",
        mimeType: "image/png",
        size: 3,
        path: "/home/u/.paseo-rs/uploads/u7/x.png",
      },
      error: null,
    });
    const sent = daemon.uploads.filter((u) => u.channel === 11);
    expect(sent.at(-1)?.flags).toBe(FRAME_END);
  });

  it("removes and clones projects", async () => {
    daemon.methods.set("project.remove", () => ({ ok: true }));
    const cloned: Project = {
      id: "p3",
      path: "/home/u/dev/repo",
      name: "repo",
      git: true,
      created_at: 1,
    };
    daemon.methods.set("project.clone", (p) => ({
      project: { ...cloned, path: p.dir ?? "/home/u/code/repo" },
      workspace: { ...workspace, id: "w3", project_id: "p3", path: p.dir ?? "/home/u/code/repo" },
    }));
    daemon.methods.set("fs.suggest", () => [{ path: "/home/u/dev", name: "dev", git: false }]);
    const c = client();
    await c.connect();
    await c.fetchWorkspaces();

    expect(await c.removeProject("p1")).toEqual({ removedWorkspaceIds: ["w1"] });
    expect(calls("project.remove")[0].params).toEqual({ id: "p1" });

    const viaSsh = await c.cloneGithubProject({
      repo: "acme/repo",
      targetDirectory: "/srv/",
      cloneProtocol: "ssh",
    });
    expect(calls("project.clone")[0].params).toEqual({
      url: "git@github.com:acme/repo.git",
      dir: "/srv/repo",
    });
    expect(viaSsh).toMatchObject({
      checkoutPath: "/srv/repo",
      error: null,
      project: { projectId: "p3" },
    });

    await c.cloneGithubProject({
      repo: "https://github.com/acme/repo.git",
      targetDirectory: "~/dev",
    });
    expect(calls("project.clone")[1].params).toEqual({
      url: "https://github.com/acme/repo.git",
      dir: "/home/u/dev/repo",
    });

    daemon.methods.set("project.clone", () => {
      throw new FakeError("conflict", "target exists");
    });
    const failed = await c.cloneGithubProject({ repo: "acme/repo", targetDirectory: "/srv" });
    expect(failed).toMatchObject({ project: null, checkoutPath: null, error: "target exists" });
  });

  it("imports a provider session as an agent", async () => {
    daemon.methods.set("agent.import", () => agent("a9"));
    const c = client();
    await c.connect();
    const snap = await c.importAgent({
      providerId: "claude",
      providerHandleId: "sess-1",
      cwd: "/repo",
    });
    expect(snap.id).toBe("a9");
    expect(calls("agent.import")[0].params).toEqual({
      provider: "claude",
      session_id: "sess-1",
      workspace_id: "w1",
    });
  });

  it("lists importable sessions with agent.sessions.list", async () => {
    daemon.methods.set("provider.list", () => [
      { id: "claude", name: "Claude Code", available: true, models: [], modes: [] },
    ]);
    daemon.methods.set("agent.sessions.list", () => [
      {
        provider: "claude",
        session_id: "s2",
        cwd: "/repo",
        title: "Fix login",
        last_prompt: "and the tests",
        last_activity_at: 2000,
      },
      { provider: "claude", session_id: "s1", cwd: "/repo", last_activity_at: 1000 },
    ]);
    const c = client();
    await c.connect();
    const r = await c.fetchRecentProviderSessions({
      cwd: "/repo",
      providers: ["claude"],
      limit: 10,
    });
    expect(calls("agent.sessions.list")[0].params).toEqual({
      cwd: "/repo",
      limit: 10,
      provider: "claude",
    });
    expect(r.entries).toEqual([
      {
        providerId: "claude",
        providerLabel: "Claude Code",
        providerHandleId: "s2",
        cwd: "/repo",
        title: "Fix login",
        firstPromptPreview: null,
        lastPromptPreview: "and the tests",
        lastActivityAt: "1970-01-01T00:00:02.000Z",
      },
      expect.objectContaining({ providerHandleId: "s1", title: null }),
    ]);
    const searched = await c.fetchRecentProviderSessions({ cwd: "/repo", query: "LOGIN" });
    expect(searched.entries.map((e) => e.providerHandleId)).toEqual(["s2"]);
  });

  it("maps daemon.status onto the daemon status and diagnostics", async () => {
    daemon.methods.set("daemon.status", () => ({
      host_id: "h1",
      host_name: "box",
      version: "0.1.0",
      uptime_secs: 60,
      pid: 42,
      home: "/home/u/.paseo-rs",
      listen: "127.0.0.1:7767",
      log_file: "/home/u/.paseo-rs/daemon.log",
      agents: 3,
      terminals: null,
      workspaces: 2,
      providers: [{ id: "claude", name: "Claude Code", on_path: true }],
    }));
    const c = client();
    await c.connect();
    const st = await c.getDaemonStatus();
    expect(st).toMatchObject({
      serverId: "h1",
      version: "0.1.0",
      pid: 42,
      listen: "127.0.0.1:7767",
      providers: [{ provider: "claude", available: true }],
    });
    expect(c.getLastServerInfoMessage()?.features?.daemonDiagnostics).toBe(true);
    const diag = await c.collectDiagnostics();
    expect(diag.diagnostic).toContain("Daemon diagnostics: box");
    expect(diag.diagnostic).toContain("  Terminals: unknown");
    expect(diag.diagnostic).toContain("  Provider Claude Code: on PATH");
  });

  it("closes every daemon subscription when the app releases its observers", async () => {
    daemon.topics.set("terminals", { snapshot: () => [] });
    daemon.topics.set("terminal.output", {
      binary: true,
      snapshot: () => ({ cols: 80, rows: 24, replay: "" }),
    });
    daemon.topics.set("git.status", { snapshot: () => ({ ahead: 0, behind: 0, files: [] }) });
    daemon.methods.set("git.diff", () => ({ files: [] }));
    daemon.topics.set("fs.file", { snapshot: () => ({ text: "x", size: 1, binary: false }) });
    daemon.topics.set("agent.timeline", { snapshot: () => [] });
    daemon.methods.set("agent.timeline.page", () => ({ items: [], has_more: false }));
    daemon.methods.set("agent.permissions", () => []);
    agents.upsert(agent("a1", "idle"), { skipSend: true });
    const c = client();
    await c.connect();
    const baseline = daemon.subCount;
    for (let round = 0; round < 3; round++) {
      const subs = [
        c.observeAgents({}),
        c.observeWorkspaces({}),
        c.observeTimeline(["a1"]),
        c.observeTerminals({ workspaceId: "w1" }),
        c.observeTerminal("t1", () => {}),
        c.observeDiff({
          cwd: "/repo",
          base: { kind: "rev", rev: "HEAD" },
          head: { kind: "worktree" },
        }),
        c.observeFile({ cwd: "/repo", path: "a.ts" }),
      ];
      await Promise.all(subs.map((s) => s.ready));
      expect(daemon.subCount).toBeGreaterThan(baseline);
      await Promise.all(subs.map((s) => s.release()));
      await until(() => daemon.subCount === baseline);
    }
  });

  it("wraps project.trust and project.trust.status", async () => {
    daemon.methods.set("project.trust.status", () => ({
      trusted: false,
      hash: "abc",
      sections: ["scripts"],
    }));
    daemon.methods.set("project.trust", (p) => ({
      trusted: !p.revoke,
      hash: "abc",
      sections: ["scripts"],
    }));
    const c = client();
    await c.connect();
    expect(await c.getProjectTrustStatus("/repo")).toMatchObject({ trusted: false });
    expect(calls("attention.clear")).toEqual([]);
    expect((await c.trustProject("/repo", { hash: "abc" })).trusted).toBe(true);
    expect((await c.trustProject("/repo", { revoke: true })).trusted).toBe(false);
    expect(calls("project.trust").map((m) => m.params)).toEqual([
      { path: "/repo", hash: "abc" },
      { path: "/repo", revoke: true },
    ]);
    // A trusted project's leftover project_untrusted attention is cleared.
    daemon.methods.set("project.trust.status", () => ({
      trusted: true,
      hash: "abc",
      sections: [],
    }));
    daemon.methods.set("attention.clear", () => ({ cleared: 1 }));
    await c.getProjectTrustStatus("/repo");
    expect(calls("attention.clear").map((m) => m.params)).toEqual([
      { target: "/repo", kind: "project_untrusted" },
    ]);
  });

  it("reports project_untrusted attention and gates it with features", async () => {
    attention.upsert(
      {
        id: "at1",
        kind: "agent_finished",
        target: "a1",
        workspace_id: "w1",
        title: "",
        created_at: 1,
      },
      { skipSend: true },
    );
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()!.features).toMatchObject({
      ntfyNotifications: true,
      projectTrust: true,
    });
    const seen: { path: string; workspaceId: string }[][] = [];
    const off = c.observeUntrustedProjects((projects) => seen.push(projects));
    await until(() => seen.length === 1);
    expect(seen[0]).toEqual([]);
    attention.upsert({
      id: "at2",
      kind: "project_untrusted",
      target: "/repo",
      workspace_id: "w1",
      title: "",
      created_at: 2,
    });
    await until(() => seen.length === 2);
    expect(seen[1]).toEqual([{ path: "/repo", workspaceId: "w1" }]);
    attention.remove("at2");
    await until(() => seen.length === 3);
    expect(seen[2]).toEqual([]);
    off();
  });

  it("maps notify.* and makes push token registration a quiet no-op", async () => {
    const cfg = {
      enabled: true,
      topic: "paseo-abc",
      server: "https://ntfy.sh",
      subscribe_url: "https://ntfy.sh/paseo-abc",
    };
    daemon.methods.set("notify.config.get", () => cfg);
    daemon.methods.set("notify.config.set", (p) => ({
      ...cfg,
      ...(p as object),
      unreached: ["h2"],
    }));
    daemon.methods.set("notify.subscribe_url", () => ({
      url: "https://ntfy.sh/paseo-abc",
      app_url: "ntfy://ntfy.sh/paseo-abc?display=Paseo",
      topic: "paseo-abc",
      server: "https://ntfy.sh",
    }));
    const c = client();
    await c.connect();
    expect(() => c.registerPushToken("expo-token")).not.toThrow();
    await expect(c.unregisterPushToken("expo-token")).resolves.toBeUndefined();
    expect(await c.getNotifyConfig()).toEqual(cfg);
    const set = await c.setNotifyConfig({ enabled: false, topic: "mine" });
    expect(set).toMatchObject({ enabled: false, topic: "mine", unreached: ["h2"] });
    expect(calls("notify.config.set")[0].params).toEqual({ enabled: false, topic: "mine" });
    expect((await c.getNotifySubscribeUrl()).app_url).toBe(
      "ntfy://ntfy.sh/paseo-abc?display=Paseo",
    );
    expect(daemon.received.some((m) => String(m.call ?? "").includes("push"))).toBe(false);
  });

  it("maps groq.key.* and re-sends server_info after a key change", async () => {
    let stored = "";
    daemon.methods.set("groq.key.status", () => ({
      set: stored !== "",
      source: stored ? "stored" : "none",
    }));
    daemon.methods.set("groq.key.set", (p) => {
      stored = String((p as Json).key);
      return { set: stored !== "", source: stored ? "stored" : "none" };
    });
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities: stored ? ["dictation"] : [],
    }));
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.capabilities?.voice?.dictation.enabled).toBe(false);
    expect(await c.getGroqKeyStatus()).toEqual({ set: false, source: "none" });
    const statuses: unknown[] = [];
    c.on("status", (m) => statuses.push(m));
    expect(await c.setGroqKey("gsk_123")).toEqual({ set: true, source: "stored" });
    expect(calls("groq.key.set")[0].params).toEqual({ key: "gsk_123" });
    expect(c.getLastServerInfoMessage()?.capabilities?.voice?.dictation.enabled).toBe(true);
    expect(statuses).toHaveLength(1);
  });

  it("surfaces groq.key.set's conflict when the key is in the config", async () => {
    daemon.methods.set("groq.key.set", () => {
      throw new FakeError("conflict", "the Groq key is set in config.toml");
    });
    const c = client();
    await c.connect();
    await expect(c.setGroqKey("gsk_123")).rejects.toMatchObject({ code: "conflict" });
  });

  it("reads skills held back by a same-named folder as installed, so reconcile succeeds", async () => {
    // A host that already has `paseo*` skill folders the daemon does not manage (another Paseo
    // install put them there): the daemon leaves them alone and reports `conflict`. Onboarding's
    // Continue waits for reconcile to read as installed, so `not-installed` here stalled it.
    const list = () => ({
      selection: { mode: "all" },
      targets: ["~/.claude/skills"],
      skills: [
        { name: "paseo", description: "", custom: false, selected: true, state: "conflict" },
        {
          name: "paseo-handoff",
          description: "",
          custom: false,
          selected: true,
          state: "conflict",
        },
      ],
    });
    daemon.methods.set("skill.list", list);
    daemon.methods.set("skill.select", list);
    const c = client();
    await c.connect();
    const status = await c.reconcileAgentSkills();
    expect(status).toEqual({
      state: "up-to-date",
      ops: [],
      available: ["paseo", "paseo-handoff"],
      installed: [],
      selection: { mode: "all" },
    });
  });

  it("maps skills status, save with confirmation and the legacy import", async () => {
    let selection: Json | null = { mode: "custom", skills: ["paseo", "old"] };
    const list = () => ({
      selection,
      targets: ["~/.claude/skills"],
      skills: [
        { name: "paseo", description: "", custom: false, selected: true, state: "installed" },
        { name: "old", description: "", custom: false, selected: true, state: "outdated" },
        { name: "new", description: "", custom: false, selected: false, state: "not_installed" },
      ],
    });
    daemon.methods.set("skill.list", list);
    daemon.methods.set("skill.select", (p) => {
      selection = p;
      return list();
    });
    daemon.methods.set("skill.uninstall", () => ({ ...list(), selection: null }));
    const c = client();
    await c.connect();
    const status = await c.getAgentSkillsStatus();
    expect(status).toEqual({
      state: "drift",
      ops: [{ kind: "update", name: "old" }],
      available: ["paseo", "old", "new"],
      installed: ["paseo", "old"],
      selection: { mode: "custom", skills: ["paseo", "old"] },
    });

    const ask = await c.saveAgentSkillsSelection({ mode: "custom", skills: ["paseo"] });
    expect(ask.confirmationRequired).toEqual({ removals: ["old"] });
    expect(calls("skill.select")).toHaveLength(0);
    const saved = await c.saveAgentSkillsSelection({ mode: "custom", skills: ["paseo"] }, ["old"]);
    expect(saved.confirmationRequired).toBeNull();
    expect(calls("skill.select")[0].params).toEqual({ mode: "custom", skills: ["paseo"] });

    await c.reconcileAgentSkills();
    expect(calls("skill.select")[1].params).toEqual({ mode: "custom", skills: ["paseo"] });
    expect((await c.uninstallAgentSkills()).state).toBe("not-installed");

    expect(await c.importLegacyAgentSkillsSelection({ mode: "all" })).toEqual({
      imported: false,
      selection: { mode: "custom", skills: ["paseo"] },
    });
    selection = null;
    expect(await c.importLegacyAgentSkillsSelection({ mode: "all" })).toEqual({
      imported: true,
      selection: { mode: "all" },
    });
  });

  it("answers features v1 leaves out with empty results instead of errors", async () => {
    const c = client();
    await c.connect();
    expect(await c.scheduleList()).toMatchObject({ schedules: [], error: null });
    expect(await c.listCommands({ agentId: "a1" })).toMatchObject({ agentId: "a1", commands: [] });
    // No forge: no sign-in prompt.
    expect(await c.checkoutPrStatus("/repo")).toMatchObject({
      cwd: "/repo",
      status: null,
      authState: "no_remote",
    });
    expect(await c.listCheckoutWorktrees("/repo")).toEqual([]);
    expect(await c.stashList("/repo")).toMatchObject({ entries: [], error: null });
    expect(
      await c.listProviderControls({ provider: "claude", cwd: "/repo" } as Parameters<
        DaemonClient["listProviderControls"]
      >[0]),
    ).toMatchObject({ provider: "claude", controls: [], options: {}, error: null });
    expect(await c.getPluginCatalog()).toEqual([]);
    expect(await c.listProviderUsage()).toMatchObject({ providers: [] });
    // The desktop app registers its browser; the registration settles and no request follows.
    const browser = c.registerBrowserHost({} as Parameters<DaemonClient["registerBrowserHost"]>[0]);
    const snapshots: unknown[] = [];
    browser.subscribe({ snapshot: (s) => snapshots.push(s), update: () => {} });
    await expect(browser.ready).resolves.toMatchObject({ subscriptionId: expect.any(String) });
    expect(snapshots).toHaveLength(1);
    await browser.release();
    // None of them reached the daemon.
    expect(
      daemon.received.filter((m) => typeof m.call === "string" && m.call !== "host.info"),
    ).toEqual([]);
  });
});

describe("plugins and usage", () => {
  const wireReport = {
    id: "claude-usage:me@example.com",
    source_id: "claude-usage",
    source_label: "Claude",
    icon: "claude",
    account: { label: "me@example.com" },
    fetched_at: "2026-12-03T10:00:00.000Z",
    successful_at: "2026-12-03T10:00:00.000Z",
    default_enabled: true,
    report: {
      status: "available",
      plan_label: "Max",
      observed_at: "2026-12-03T09:59:00.000Z",
      windows: [
        {
          id: "five_hour",
          label: "5 hours",
          short_label: "5h",
          used_pct: 40,
          resets_at: "2026-12-03T12:00:00.000Z",
          duration_seconds: 18000,
        },
      ],
      balances: [{ id: "extra", label: "Extra usage", used: 1, unit: "usd", resets_at: null }],
    },
  };
  const report = {
    id: "claude-usage:me@example.com",
    sourceId: "claude-usage",
    sourceLabel: "Claude",
    icon: "claude",
    account: { label: "me@example.com" },
    fetchedAt: "2026-12-03T10:00:00.000Z",
    successfulAt: "2026-12-03T10:00:00.000Z",
    defaultEnabled: true,
    report: {
      status: "available",
      planLabel: "Max",
      observedAt: "2026-12-03T09:59:00.000Z",
      windows: [
        {
          id: "five_hour",
          label: "5 hours",
          shortLabel: "5h",
          usedPct: 40,
          resetsAt: "2026-12-03T12:00:00.000Z",
          durationSeconds: 18000,
        },
      ],
      balances: [{ id: "extra", label: "Extra usage", used: 1, unit: "usd", resetsAt: null }],
    },
  };
  const expired = {
    id: "codex-usage:default",
    source_id: "codex-usage",
    source_label: "Codex",
    account: {},
    fetched_at: "2026-12-03T10:00:01.000Z",
    report: {
      status: "unavailable",
      problem: { kind: "expired", expires_at: "2026-12-01T00:00:00.000Z", refreshed_by: "codex" },
    },
    login_errors: [{ harness: "pi", report: { status: "error", error: "no auth" } }],
  };

  function usageHost(): void {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities: ["usage"],
    }));
  }

  it("leaves usage off until the host advertises the usage capability", async () => {
    daemon.methods.set("provider.list", () => []);
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.features?.usageSources).toBeUndefined();
    expect((await c.getDaemonConfig()).config.usage).toEqual({ enabled: false });
    await expect(c.listUsageReports()).rejects.toThrow("Update the host to see usage.");
    expect(calls("usage.list")).toEqual([]);
  });

  it("turns usage on for a host with the usage capability", async () => {
    usageHost();
    daemon.methods.set("provider.list", () => []);
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.features?.usageSources).toBe(true);
    expect((await c.getDaemonConfig()).config.usage).toEqual({ enabled: true });
  });

  it("reports terminal agent hooks on for a host with the terminal_agent_hooks capability", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities: ["terminal_agent_hooks"],
    }));
    daemon.methods.set("provider.list", () => []);
    const c = client();
    await c.connect();
    expect((await c.getDaemonConfig()).config.enableTerminalAgentHooks).toBe(true);
  });

  it("streams usage.list's usage.report events as reports, then returns the list", async () => {
    usageHost();
    daemon.methods.set("usage.list", async (_params, _msg, emit) => {
      emit("usage.report", wireReport);
      emit("usage.report", expired);
      return { reports: [wireReport, expired] };
    });
    const c = client();
    await c.connect();
    const streamed: unknown[] = [];
    const result = await c.listUsageReports({ forceRefresh: true, requestId: "r1" }, (r) =>
      streamed.push(r),
    );
    const codex = {
      id: "codex-usage:default",
      sourceId: "codex-usage",
      sourceLabel: "Codex",
      account: {},
      fetchedAt: "2026-12-03T10:00:01.000Z",
      report: {
        status: "unavailable",
        problem: { kind: "expired", expiresAt: "2026-12-01T00:00:00.000Z", refreshedBy: "codex" },
      },
      loginErrors: [{ harness: "pi", report: { status: "error", error: "no auth" } }],
    };
    expect(streamed).toEqual([report, codex]);
    expect(result).toEqual({ requestId: "r1", reports: [report, codex] });
    expect(calls("usage.list")[0].params).toEqual({ force: true });

    await c.listUsageReports({ agentId: "a1" });
    expect(calls("usage.list")[1].params).toEqual({ agent_id: "a1" });
    await c.listUsageReports({ reportIds: ["codex-usage:default"] });
    expect(calls("usage.list")[2].params).toEqual({ ids: ["codex-usage:default"] });
  });

  it("maps plugin.list onto the Settings → Plugins rows", async () => {
    daemon.methods.set("plugin.list", () => ({
      plugins: [
        {
          id: "claude-usage",
          name: "Claude usage",
          builtin: true,
          enabled: true,
          status: "ok",
          contributes: {},
        },
        {
          id: "tunnel",
          name: "Tunnel",
          builtin: false,
          enabled: true,
          status: "failed",
          error: "exit 1",
          contributes: {},
        },
        {
          id: "codex-usage",
          name: "Codex usage",
          builtin: true,
          enabled: false,
          status: "stopped",
          contributes: {},
        },
      ],
    }));
    const c = client();
    await c.connect();
    expect(await c.listPlugins()).toEqual([
      { id: "claude-usage", name: "Claude usage", path: "", enabled: true, status: "running" },
      { id: "tunnel", name: "Tunnel", path: "", enabled: true, status: "failed", error: "exit 1" },
      { id: "codex-usage", name: "Codex usage", path: "", enabled: false, status: "disabled" },
    ]);
  });
});

describe("diffParams", () => {
  const worktree = { kind: "worktree" };
  it.each([
    ["uncommitted", { base: { kind: "rev", rev: "HEAD" }, head: worktree }, {}],
    [
      "base",
      { base: { kind: "rev", rev: "main" }, head: { kind: "rev", rev: "HEAD" }, mergeBase: true },
      { base: "main...HEAD" },
    ],
    [
      "all",
      { base: { kind: "rev", rev: "main" }, head: worktree, mergeBase: true },
      { base: "main", merge_base: true },
    ],
    ["staged", { base: { kind: "rev", rev: "HEAD" }, head: { kind: "index" } }, { staged: true }],
  ])("maps %s", (_name, compare, params) => {
    expect(diffParams(compare)).toEqual(params);
  });
});

describe("QA fixes", () => {
  it("maps session select options to composer controls and sets them with agent.set_option", async () => {
    let level = "low";
    daemon.methods.set("agent.options.list", () => ({
      options: [
        { id: "mode", name: "Mode", category: "mode", current: "ask", choices: [] },
        {
          id: "effort",
          name: "Effort",
          category: "thought_level",
          current: level,
          choices: [
            { id: "low", name: "Low" },
            { id: "high", name: "High" },
          ],
        },
        {
          id: "speed",
          name: "Speed",
          current: "fast",
          choices: [
            { id: "fast", name: "Fast" },
            { id: "slow", name: "Slow" },
          ],
        },
      ],
    }));
    daemon.methods.set("agent.set_option", (p) => {
      level = p.value as string;
      return agent("a1");
    });
    const c = client();
    await c.connect();
    const sub = c.observeAgents({});
    const updates: Json[] = [];
    sub.subscribe({ snapshot: () => {}, update: (m) => updates.push(m as unknown as Json) });
    await sub.ready;
    agents.upsert({ ...agent("a1"), model: "default", capabilities: ["set_option"] });
    const hasControls = (u: Json) => JSON.stringify(u).includes("Speed");
    await until(() => updates.some(hasControls));
    const snapshot = (updates.at(-1) as { payload: { agent: Record<string, unknown> } }).payload
      .agent;
    expect(snapshot.model).toBeNull();
    // The thinking level has the thinking picker, not a control.
    expect(snapshot.thinkingOptionId).toBe("low");
    expect(snapshot.controls).toEqual([
      {
        type: "select",
        key: "speed",
        label: "Speed",
        choices: [
          { value: "fast", label: "Fast" },
          { value: "slow", label: "Slow" },
        ],
      },
    ]);
    expect(snapshot.options).toEqual({ speed: "fast" });

    await c.setAgentOptions("a1", { effort: "high" });
    await c.setAgentThinkingOption("a1", "low");
    expect(calls("agent.set_option").map((m) => m.params)).toEqual([
      { id: "a1", key: "effort", value: "high" },
      { id: "a1", key: "thought_level", value: "low" },
    ]);
    await expect(c.setAgentOptions("a1", { effort: null })).rejects.toThrow(/not supported/);
  });

  it("marking read leaves pending permissions and project_untrusted alone", async () => {
    const at = (id: string, kind: Attention["kind"], workspace_id = "w1") =>
      ({ id, kind, target: "a1", workspace_id, title: "", created_at: 1 }) as Attention;
    daemon.methods.set("attention.list", () => [
      at("f", "agent_finished"),
      at("p", "permission_pending"),
      at("u", "project_untrusted"),
      at("t", "terminal_waiting"),
      at("o", "agent_finished", "w2"),
    ]);
    daemon.methods.set("attention.clear", () => ({ cleared: 1 }));
    const c = client();
    await c.connect();
    await c.clearWorkspaceAttention("w1");
    await c.clearAgentAttention("a1");
    expect(calls("attention.clear").map((m) => m.params)).toEqual([
      { id: "f" },
      { id: "t" },
      { target: "a1", kind: "agent_finished" },
      { target: "a1", kind: "agent_error" },
    ]);
  });

  it("buckets workspaces by terminal activity and ignores project_untrusted", () => {
    const term = (activity?: Terminal["activity"]) =>
      ({
        id: "t",
        workspace_id: "w",
        title: "",
        cols: 80,
        rows: 24,
        running: true,
        created_at: 1,
        activity,
      }) as Terminal;
    const att = (kind: Attention["kind"]) =>
      ({ id: kind, kind, target: "x", workspace_id: "w", title: "", created_at: 1 }) as Attention;
    expect(workspaceBucket([], [att("project_untrusted")], [])).toBe("done");
    expect(workspaceBucket([], [], [term("running")])).toBe("running");
    expect(workspaceBucket([], [], [term("needs_input")])).toBe("needs_input");
    expect(workspaceBucket([], [att("terminal_waiting")], [term("idle")])).toBe("attention");
    expect(workspaceBucket([], [], [term("idle")])).toBe("done");
  });

  it("maps ACP tool kinds to typed details and gives the permission card the tool's diff", async () => {
    const timeline = new FakeCollection<TimelineItem>(daemon, "agent.timeline", { id: "a1" });
    daemon.methods.set("agent.timeline.page", () => ({ items: [], has_more: false }));
    daemon.methods.set("agent.permissions", () => []);
    agents.upsert(agent("a1", "running"), { skipSend: true });
    const c = client();
    await c.connect();
    const items: Json[] = [];
    const requests: Json[] = [];
    c.on("agent_stream", (m) => {
      const event = (m as unknown as { payload: { event: Json } }).payload.event;
      if (event.type === "timeline") items.push(event.item as Json);
      if (event.type === "permission_requested") requests.push(event.request as Json);
    });
    await c.observeTimeline(["a1"]).ready;
    const tool = (id: string, data: Json, index: number): TimelineItem => ({
      id,
      agent_id: "a1",
      index,
      kind: "tool_call",
      data: { status: "completed", ...data },
      done: true,
      created_at: 5,
    });
    timeline.upsert(
      tool(
        "t1",
        {
          tool_call_id: "c1",
          kind: "edit",
          title: "Edit a.ts",
          input: { file_path: "/repo/a.ts" },
          content: [{ type: "diff", path: "/repo/a.ts", oldText: "a", newText: "b" }],
        },
        0,
      ),
    );
    timeline.upsert(
      tool(
        "t2",
        { tool_call_id: "c2", kind: "execute", title: "ls", input: { command: "ls -la" } },
        1,
      ),
    );
    timeline.upsert(
      tool(
        "t3",
        {
          tool_call_id: "c3",
          kind: "read",
          title: "Read",
          locations: [{ path: "/repo/b.ts" }],
          content: [{ type: "content", content: { type: "text", text: "body" } }],
        },
        2,
      ),
    );
    timeline.upsert({
      id: "p1",
      agent_id: "a1",
      index: 3,
      kind: "permission",
      data: { request_id: "r1", title: "Edit a.ts", tool_call_id: "c1", options: [] },
      done: false,
      created_at: 5,
    });
    await until(() => items.length === 3 && requests.length === 1);
    expect(items.map((i) => i.detail)).toEqual([
      { type: "edit", filePath: "/repo/a.ts", oldString: "a", newString: "b" },
      { type: "shell", command: "ls -la", output: undefined },
      {
        type: "read",
        filePath: "/repo/b.ts",
        content: "body",
        offset: undefined,
        limit: undefined,
      },
    ]);
    expect(requests[0]).toMatchObject({
      detail: { type: "edit", filePath: "/repo/a.ts", newString: "b" },
      input: { file_path: "/repo/a.ts" },
    });
  });

  it("removes a terminal when the app kills it, so its tab closes", async () => {
    daemon.methods.set("terminal.remove", () => ({ ok: true }));
    const c = client();
    await c.connect();
    expect(await c.killTerminal("t1")).toMatchObject({ terminalId: "t1", success: true });
    expect(calls("terminal.remove")[0].params).toEqual({ id: "t1" });
    expect(calls("terminal.kill")).toEqual([]);
  });

  it("builds the host config from provider.list", async () => {
    daemon.methods.set("provider.list", () => [
      { id: "claude", name: "Claude Code", available: true, models: [], modes: [] },
      { id: "codex", name: "Codex", available: false, models: [], modes: [] },
    ]);
    const c = client();
    await c.connect();
    const { config } = await c.getDaemonConfig();
    expect(config).toEqual({
      relay: { enabled: false },
      mcp: { enabled: true, injectIntoAgents: true },
      usage: { enabled: false },
      browserTools: { enabled: false },
      providers: { claude: { enabled: true }, codex: { enabled: true } },
      metadataGeneration: { providers: [] },
      autoArchiveAfterMerge: false,
      enableTerminalAgentHooks: false,
      appendSystemPrompt: "",
      pluginsEnabled: false,
      // Only installed providers: codex is unavailable, so the menu offers Claude alone.
      terminalProfiles: [expect.objectContaining({ id: "claude", command: "claude" })],
    });
    // Shares the provider snapshot's cached provider.list.
    await c.getProvidersSnapshot();
    expect(calls("provider.list")).toHaveLength(1);
  });

  it("accepts mcp.injectIntoAgents as a no-op and refuses other host settings", async () => {
    daemon.methods.set("provider.list", () => [
      { id: "claude", name: "Claude Code", available: true, models: [], modes: [] },
    ]);
    const c = client();
    await c.connect();
    expect(await c.patchDaemonConfig({ mcp: { injectIntoAgents: false } })).toMatchObject({
      config: { mcp: { injectIntoAgents: true }, providers: { claude: { enabled: true } } },
    });
    await expect(c.patchDaemonConfig({ autoArchiveAfterMerge: true })).rejects.toMatchObject({
      code: "unsupported",
    });
  });

  it("reads and writes the project config as .paseo/config.toml", async () => {
    let file: { text: string; mtime: number } | null = null;
    daemon.methods.set("file.read", (p) => {
      expect(p).toEqual({ workspace_id: "w1", path: ".paseo/config.toml" });
      if (!file) throw new FakeError("not_found", "no file");
      return { text: file.text, size: file.text.length, binary: false, mtime: file.mtime };
    });
    daemon.methods.set("file.write", (p) => {
      if (p.if_mtime !== undefined && p.if_mtime !== file?.mtime) {
        throw new FakeError("conflict", "changed", { mtime: file?.mtime ?? 0, size: 1 });
      }
      file = { text: String(p.text), mtime: (file?.mtime ?? 0) + 1000 };
      return { path: p.path, size: file.text.length };
    });
    const c = client();
    await c.connect();
    expect(await c.readProjectConfig("/repo")).toMatchObject({
      ok: true,
      config: null,
      revision: null,
    });

    file = { text: '[mcp.db]\ncommand = "db"\n\n[scripts]\ndev = "npm run dev"\n', mtime: 1000 };
    const read = await c.readProjectConfig("/repo");
    expect(read).toMatchObject({
      ok: true,
      config: {
        worktree: { setup: [], teardown: [] },
        scripts: { dev: { command: "npm run dev" } },
      },
      revision: { mtimeMs: 1000 },
    });

    const written = await c.writeProjectConfig({
      repoRoot: "/repo",
      config: {
        worktree: { setup: ["npm ci"] },
        scripts: { dev: { command: "npm run dev", type: "service", port: 3000 } },
      },
      expectedRevision: { mtimeMs: 1000, size: 0 },
    });
    expect(written).toMatchObject({
      ok: true,
      config: { worktree: { setup: ["npm ci"] }, scripts: { dev: { command: "npm run dev" } } },
      revision: { mtimeMs: 2000 },
    });
    expect(calls("file.write")[0].params).toMatchObject({ if_mtime: 1000 });
    // The sections the app has no field for stay.
    expect(file!.text).toContain("[mcp.db]");

    const stale = await c.writeProjectConfig({
      repoRoot: "/repo",
      config: {},
      expectedRevision: { mtimeMs: 1000, size: 0 },
    });
    expect(stale).toMatchObject({
      ok: false,
      error: { code: "stale_project_config", currentRevision: { mtimeMs: 2000 } },
    });
  });
});

describe("terminal rename, stash, project mkdir, commits", () => {
  it("renames a terminal with a trimmed title and reports a refusal", async () => {
    daemon.methods.set("terminal.rename", (p) => {
      if (p.title === "") throw new FakeError("bad_request", "title must be 1-200 chars");
      return null;
    });
    const c = client();
    await c.connect();
    const ok = await c.renameTerminal({ terminalId: "t1", title: "  build  ", requestId: "r1" });
    expect(ok).toEqual({ requestId: "r1", success: true, error: null });
    expect(calls("terminal.rename")[0].params).toEqual({ id: "t1", title: "build" });
    const bad = await c.renameTerminal({ terminalId: "t1", title: "   " });
    expect(bad).toMatchObject({ success: false, error: "title must be 1-200 chars" });
  });

  it("saves a named stash and pops the newest, mapping conflict and no stash", async () => {
    daemon.methods.set("git.stash.save", () => ({ stashed: true }));
    let pop: () => unknown = () => ({ ok: true });
    daemon.methods.set("git.stash.pop", () => pop());
    const c = client();
    await c.connect();
    expect(await c.stashSave("/repo", { branch: "feat" })).toMatchObject({
      success: true,
      error: null,
    });
    expect(calls("git.stash.save")[0].params).toEqual({
      workspace_id: "w1",
      message: "paseo-auto-stash: feat",
    });
    expect(await c.stashPop("/repo", 0)).toMatchObject({ success: true, error: null });
    expect(calls("git.stash.pop")[0].params).toEqual({ workspace_id: "w1" });
    pop = () => {
      throw new FakeError("conflict", "stash pop conflicted", { conflicted: ["a.ts", "b.ts"] });
    };
    const conflicted = await c.stashPop("/repo", 0);
    expect(conflicted.error?.code).toBe("MERGE_CONFLICT");
    expect(conflicted.error?.message).toContain("a.ts, b.ts");
    pop = () => {
      throw new FakeError("not_found", "no stash");
    };
    expect((await c.stashPop("/repo", 0)).error?.message).toBe("There is no stash to restore");
    // Only the newest stash can be popped: an older index never reaches the daemon.
    const before = calls("git.stash.pop").length;
    expect((await c.stashPop("/repo", 2)).success).toBe(false);
    expect(calls("git.stash.pop")).toHaveLength(before);
  });

  it("creates a project directory and maps project.create errors", async () => {
    const made: Project = { ...project, id: "p2", path: "/home/u/new", name: "new" };
    daemon.methods.set("project.create", (p) => {
      if (p.name === "taken") throw new FakeError("conflict", "exists");
      return { project: made, workspace: { ...workspace, id: "w9", project_id: "p2" } };
    });
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage()?.features?.projectCreateDirectory === true);
    const r = await c.createProjectDirectory({ parentPath: "~", name: "new" }, "r1");
    expect(calls("project.create")[0].params).toEqual({ parent: "~", name: "new" });
    expect(r).toMatchObject({
      requestId: "r1",
      directoryPath: "/home/u/new",
      project: { projectId: "p2" },
      error: null,
      errorCode: null,
    });
    const taken = await c.createProjectDirectory({ parentPath: "~", name: "taken" });
    expect(taken).toMatchObject({ project: null, errorCode: "directory_exists", error: "exists" });
  });

  it("lists the workspace's commits then its base's, with files, and diffs one file", async () => {
    daemon.methods.set("git.status", () => ({
      branch: "feat",
      upstream: "origin/feat",
      ahead: 1,
      behind: 0,
      base: { ref: "main", ahead: 2, behind: 0 },
      files: [],
    }));
    const log = [
      { sha: "c3".padEnd(40, "0"), subject: "three", author: "Mo", at: 3000 },
      { sha: "c2".padEnd(40, "0"), subject: "two", author: "Mo", at: 2000 },
      { sha: "c1".padEnd(40, "0"), subject: "one", author: "Ann", at: 1000 },
    ];
    daemon.methods.set("git.log", (p) => (p.since_base ? log.slice(0, 2) : log));
    const file = (path: string) => ({
      path,
      status: "modified",
      binary: false,
      additions: 1,
      deletions: 0,
      patch: "@@ -1,1 +1,2 @@\n x\n+y\n",
    });
    daemon.methods.set("git.commit.diff", (p) => ({
      files: [file(`${String(p.sha).slice(0, 2)}.ts`)],
    }));
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage()?.features?.commitsList === true);
    expect(c.getLastServerInfoMessage()?.features?.commitBaseClassification).toBe(true);
    const r = await c.listCheckoutCommits("/repo");
    expect(r.baseRef).toBe("main");
    const row = (x: (typeof r.commits)[number]) => [
      x.subject,
      x.isOnBase,
      x.isOnRemote,
      x.files.map((f) => f.path),
    ];
    expect(r.commits.map(row)).toEqual([
      ["three", false, false, ["c3.ts"]],
      ["two", false, true, ["c2.ts"]],
      ["one", true, true, ["c1.ts"]],
    ]);
    expect(r.commits[0]).toMatchObject({
      shortSha: "c300000",
      authorName: "Mo",
      authorDate: new Date(3000).toISOString(),
    });
    const diff = await c.getCommitFileDiff("/repo", log[0].sha, "c3.ts");
    expect(diff.file?.path).toBe("c3.ts");
    expect(diff.file?.hunks).toHaveLength(1);
    expect((await c.getCommitFileDiff("/repo", log[0].sha, "nope.ts")).file).toBeNull();
    // A commit never changes, so its diff is fetched once.
    expect(
      calls("git.commit.diff").filter((m) => (m.params as Json).sha === log[0].sha),
    ).toHaveLength(1);
  });

  it("maps git.status base and upstream_gone onto the checkout status", async () => {
    let status: Json = {
      branch: "feat",
      upstream: "origin/feat",
      ahead: 1,
      behind: 2,
      base: { ref: "develop", ahead: 5, behind: 3 },
      files: [],
    };
    daemon.methods.set("git.status", () => status);
    const c = client();
    await c.connect();
    expect(await c.getCheckoutStatus("/repo")).toMatchObject({
      baseRef: "develop",
      aheadBehind: { ahead: 5, behind: 3 },
      aheadOfOrigin: 1,
      behindOfOrigin: 2,
      upstreamState: "tracked",
    });
    status = {
      branch: "feat",
      upstream: "origin/feat",
      upstream_gone: true,
      ahead: 0,
      behind: 0,
      files: [],
    };
    expect(await c.getCheckoutStatus("/repo")).toMatchObject({
      upstreamState: "gone",
      upstreamRef: null,
      aheadBehind: null,
      aheadOfOrigin: null,
    });
  });
});

describe("tool call detail", () => {
  const item = (data: Record<string, unknown>, kind: TimelineItem["kind"] = "tool_call") =>
    ({ id: "i1", agent_id: "a1", index: 0, kind, created_at: 1, data }) as unknown as TimelineItem;

  it("uses the daemon's detail with camelCase keys, tool_name and a failure message", () => {
    const edit = toToolCallItem(
      item({
        tool_call_id: "t1",
        title: "Edit a.ts",
        tool_name: "Edit",
        status: "failed",
        error: "no match",
        kind: "edit",
        detail: { type: "edit", file_path: "a.ts", old_string: "x", new_string: "y" },
      }),
    ) as unknown as Record<string, unknown>;
    expect(edit.name).toBe("Edit");
    expect(edit.error).toEqual({ message: "no match" });
    expect(edit.detail).toEqual({ type: "edit", filePath: "a.ts", oldString: "x", newString: "y" });

    const shell = toToolCallItem(
      item({ status: "failed", detail: { type: "shell", command: "ls", exit_code: 2 } }),
    ) as unknown as Record<string, unknown>;
    expect(shell.error).toEqual({ message: "Tool call failed" });
    expect(shell.detail).toEqual({ type: "shell", command: "ls", exitCode: 2 });
  });

  it("passes plan, plain_text and questions through", () => {
    const plan = toToolCallItem(item({ detail: { type: "plan", text: "1. do it" } }));
    expect((plan as { detail: unknown }).detail).toEqual({ type: "plan", text: "1. do it" });
    const asked = toToolCallItem(
      item({
        status: "completed",
        detail: {
          type: "plain_text",
          label: "Question",
          icon: "wrench",
          text: "Which?",
          questions: [{ question: "Which?", options: [{ label: "A" }], multi_select: true }],
        },
      }),
    ) as unknown as Record<string, unknown>;
    expect(asked.error).toBeNull();
    expect(asked.detail).toEqual({
      type: "plain_text",
      label: "Question",
      icon: "wrench",
      text: "Which?",
      questions: [{ question: "Which?", options: [{ label: "A" }], multiSelect: true }],
    });
  });

  it("falls back to the ACP fields when there is no detail", () => {
    const read = toToolCallItem(
      item({ kind: "read", status: "completed", locations: [{ path: "/r/a.ts" }] }),
    ) as unknown as { detail: { type: string } };
    expect(read.detail.type).not.toBe("unknown");
  });

  it("shows a plan permission as a plan card and keeps other details", () => {
    const plan = toPermissionRequest(
      item(
        { request_id: "r1", title: "Plan", detail: { type: "plan", text: "1. do it" } },
        "permission",
      ),
      "claude",
    ) as unknown as Record<string, unknown>;
    expect(plan.kind).toBe("plan");
    expect(plan.input).toEqual({ plan: "1. do it" });
    expect(plan.detail).toEqual({ type: "plan", text: "1. do it" });

    const write = toPermissionRequest(
      item(
        {
          request_id: "r2",
          title: "Write",
          kind: "edit",
          input: { file_path: "a.ts" },
          detail: { type: "write", file_path: "a.ts", content: "x" },
        },
        "permission",
      ),
      "claude",
    ) as unknown as Record<string, unknown>;
    expect(write.kind).toBe("tool");
    expect(write.detail).toEqual({ type: "write", filePath: "a.ts", content: "x" });
    expect(write.input).toEqual({ file_path: "a.ts" });

    // The card shows an edit's diff and a command the same way the tool call does.
    const edit = toPermissionRequest(
      item(
        {
          request_id: "r4",
          title: "Edit",
          kind: "edit",
          detail: { type: "edit", file_path: "a.ts", old_string: "a", new_string: "b" },
        },
        "permission",
      ),
      "claude",
    ) as unknown as Record<string, unknown>;
    expect(edit.detail).toEqual({ type: "edit", filePath: "a.ts", oldString: "a", newString: "b" });
    const shell = toPermissionRequest(
      item(
        {
          request_id: "r5",
          title: "Run",
          kind: "execute",
          detail: { type: "shell", command: "ls -la", exit_code: null },
        },
        "permission",
      ),
      "claude",
    ) as unknown as Record<string, unknown>;
    expect(shell.detail).toEqual({ type: "shell", command: "ls -la", exitCode: null });
  });

  it("shows a question item as the question form", () => {
    const q = toPermissionRequest(
      item(
        {
          request_id: "r3",
          title: "AskUserQuestion",
          question: true,
          options: [
            { id: "submit", name: "Submit", kind: "allow_once" },
            { id: "dismiss", name: "Dismiss", kind: "reject_once" },
          ],
          detail: {
            type: "plain_text",
            label: "AskUserQuestion",
            questions: [
              {
                question: "Which path?",
                header: "Path",
                options: [{ label: "Narrow", description: "One file" }, { label: "Wide" }],
                multi_select: false,
                allow_other: true,
              },
              { question: "Your name?", options: [], multi_select: false, allow_other: true },
            ],
          },
        },
        "permission",
      ),
      "claude",
    ) as unknown as Record<string, unknown>;
    expect(q.kind).toBe("question");
    expect(q.input).toEqual({
      questions: [
        {
          question: "Which path?",
          header: "Path",
          options: [{ label: "Narrow", description: "One file" }, { label: "Wide" }],
          multiSelect: false,
          allowOther: true,
        },
        {
          question: "Your name?",
          header: "Your name?",
          options: [],
          multiSelect: false,
          allowOther: true,
        },
      ],
    });
  });

  it("makes question headers unique and keys answers by field", () => {
    const q = toPermissionRequest(
      item(
        {
          request_id: "r4",
          title: "Question",
          question: true,
          options: [
            { id: "submit", name: "Submit", kind: "allow_once" },
            { id: "dismiss", name: "Dismiss", kind: "reject_once" },
          ],
          detail: {
            type: "plain_text",
            label: "Question",
            questions: [
              { field: "a", question: "Why?", header: "Why", options: [], allow_other: true },
              { field: "b", question: "Why?", header: "Why", options: [], allow_other: true },
              { question: "Old?", options: [], allow_other: true },
            ],
          },
        },
        "permission",
      ),
      "codex",
    );
    const questions = (q.input as { questions: Record<string, unknown>[] }).questions;
    expect(questions.map((x) => x.header)).toEqual(["Why", "Why (2)", "Old?"]);
    expect(questionAnswers(q, { Why: "one", "Why (2)": "two", "Old?": "three" })).toEqual({
      a: "one",
      b: "two",
      "Old?": "three",
    });
  });
});

describe("base branch and turn timing", () => {
  it("sets a workspace's base with workspace.set_base and turns on the feature", async () => {
    daemon.methods.set("workspace.set_base", (p) => ({ ...workspace, base: p.base as string }));
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage() !== null);
    expect(c.getLastServerInfoMessage()!.features).toMatchObject({ workspaceBaseBranch: true });
    expect(
      await c.setWorkspaceBaseBranch({ workspaceId: "w1", baseRef: "refs/heads/dev" }),
    ).toEqual({
      baseRef: "dev",
    });
    expect(calls("workspace.set_base")[0].params).toEqual({ workspace_id: "w1", base: "dev" });
  });

  it("lists local and remote refs for the base branch picker's exact mode", async () => {
    daemon.methods.set("git.branches", () => ({
      current: "main",
      local: ["main", "feat"],
      remote: ["origin/HEAD", "origin/main", "origin/feat-x"],
      dates: { main: 1_000_000, feat: 3_000_000, "origin/main": 2_000_000, "origin/feat-x": 500 },
    }));
    const c = client();
    await c.connect();
    const all = await c.getBranchSuggestions({ cwd: "/repo", refMode: "exact" } as never);
    expect(all.branches).toEqual(["feat", "origin/main", "main", "origin/feat-x"]);
    expect(all.branchDetails.find((b) => b.name === "origin/main")).toMatchObject({
      hasLocal: false,
      hasRemote: true,
      committerDate: 2000,
    });
    const feat = await c.getBranchSuggestions({
      cwd: "/repo",
      refMode: "exact",
      query: "feat",
    } as never);
    expect(feat.branches).toEqual(["feat", "origin/feat-x"]);
  });

  it("times a running turn from its prompt, not a later user message", async () => {
    const timeline = new FakeCollection<TimelineItem>(daemon, "agent.timeline", { id: "a1" });
    daemon.methods.set("agent.timeline.page", () => ({ items: [], has_more: false }));
    daemon.methods.set("agent.permissions", () => []);
    agents.upsert(agent("a1", "idle"), { skipSend: true });
    const user = (id: string, at: number): TimelineItem => ({
      id,
      agent_id: "a1",
      index: 0,
      kind: "user_message",
      data: { text: id },
      done: true,
      created_at: at,
    });
    const c = client();
    await c.connect();
    const started: string[] = [];
    c.on("agent_stream", (m) => {
      const p = (m as unknown as { payload: { event: Json; timestamp: string } }).payload;
      if (p.event.type === "turn_started") started.push(p.timestamp);
    });
    await c.observeAgents({}).ready;
    await c.observeTimeline(["a1"]).ready;
    timeline.upsert(user("u1", 1_000));
    agents.upsert(agent("a1", "running", 5_000));
    // A steer or a provider echo of the prompt lands mid-turn.
    timeline.upsert(user("u2", 3_000));
    await until(() => started.length === 2);
    expect(started).toEqual([new Date(1_000).toISOString(), new Date(1_000).toISOString()]);
    expect((await c.fetchAgent("a1"))?.agent.lastUserMessageAt).toBe(new Date(1_000).toISOString());

    timeline.upsert({ ...user("e1", 6_000), kind: "turn_end", data: { reason: "end_turn" } });
    agents.upsert(agent("a1", "idle", 6_000));
    timeline.upsert(user("u3", 7_000));
    agents.upsert(agent("a1", "running", 7_500));
    await until(() => started.length === 3);
    expect(started[2]).toBe(new Date(7_000).toISOString());
  });

  it("falls back to the status change time when the timeline is not open", async () => {
    agents.upsert(agent("b1", "idle"), { skipSend: true });
    const c = client();
    await c.connect();
    const sub = c.observeAgents({});
    const updates: Json[] = [];
    sub.subscribe({ snapshot: () => {}, update: (m) => updates.push(m as unknown as Json) });
    await sub.ready;
    agents.upsert(agent("b1", "running", 9_000));
    await until(() => updates.length === 1);
    agents.upsert(agent("b1", "blocked", 12_000));
    await until(() => updates.length === 2);
    expect((await c.fetchAgent("b1"))?.agent.lastUserMessageAt).toBe(new Date(9_000).toISOString());
  });
});

describe("model and thinking choices", () => {
  const level = (id: string, name: string, description: string, isDefault = false) => ({
    id,
    name,
    description,
    ...(isDefault ? { is_default: true } : {}),
  });
  const efforts = [level("low", "Low", "Light", true), level("high", "High", "Deep")];
  const variant = (effort: string, isDefault = false) => ({
    id: `gpt-6[${effort}]`,
    name: `GPT 6 (${effort})`,
    description: `Coding model. ${effort === "low" ? "Light" : "Deep"}`,
    ...(isDefault ? { is_default: true } : {}),
    thinking_options: efforts,
    default_thinking_option_id: "low",
  });

  beforeEach(() => {
    daemon.methods.set("provider.list", () => [
      {
        id: "claude",
        name: "Claude",
        available: true,
        models: [
          {
            id: "default",
            name: "Default",
            description: "Recommended",
            is_default: true,
            thinking_options: efforts,
            default_thinking_option_id: "low",
          },
        ],
        modes: [{ id: "plan", name: "Plan", description: "Plan first" }],
      },
      {
        id: "codex",
        name: "Codex",
        available: true,
        models: [variant("low"), variant("high", true)],
        modes: [],
      },
    ]);
    daemon.methods.set("agent.set_model", () => agent("a1"));
    daemon.methods.set("agent.create", (p) => ({
      ...agent("new"),
      provider: p.provider as string,
    }));
  });

  it("passes descriptions, defaults and thinking levels to the pickers", async () => {
    const c = client();
    await c.connect();
    expect((await c.listProviderModels("claude")).models).toEqual([
      {
        provider: "claude",
        id: "default",
        label: "Default",
        description: "Recommended",
        isDefault: true,
        thinkingOptions: [
          { id: "low", label: "Low", description: "Light", isDefault: true },
          { id: "high", label: "High", description: "Deep" },
        ],
        defaultThinkingOptionId: "low",
      },
    ]);
    expect((await c.listProviderModes("claude")).modes).toEqual([
      { id: "plan", label: "Plan", description: "Plan first" },
    ]);
    // codex-acp's `model[effort]` variants are one model with the efforts as thinking levels.
    expect((await c.listProviderModels("codex")).models).toEqual([
      {
        provider: "codex",
        id: "gpt-6",
        label: "GPT 6",
        description: "Coding model",
        isDefault: true,
        thinkingOptions: [
          { id: "low", label: "Low", description: "Light" },
          { id: "high", label: "High", description: "Deep", isDefault: true },
        ],
        defaultThinkingOptionId: "high",
      },
    ]);
  });

  it("sends codex the combined id and splits it back for the agent", async () => {
    agents.upsert({ ...agent("a1"), provider: "codex", model: "gpt-6[low]" }, { skipSend: true });
    const c = client();
    await c.connect();
    const listed = await c.fetchAgents();
    expect(listed.entries[0].agent).toMatchObject({ model: "gpt-6", thinkingOptionId: "low" });

    await c.setAgentThinkingOption("a1", "high");
    await c.setAgentModel("a1", "gpt-6");
    await c.createAgent({
      provider: "codex",
      workspaceId: "w1",
      model: "gpt-6",
      thinkingOptionId: "high",
    } as never);
    await c.createAgent({ provider: "codex", workspaceId: "w1", model: "gpt-6" } as never);
    await c.createAgent({
      provider: "claude",
      workspaceId: "w1",
      model: "default",
      thinkingOptionId: "high",
    } as never);
    expect(calls("agent.set_model").map((m) => m.params)).toEqual([
      { id: "a1", model: "gpt-6[high]" },
      // The agent's own effort is kept.
      { id: "a1", model: "gpt-6[low]" },
    ]);
    expect(calls("agent.create").map((m) => m.params)).toEqual([
      { workspace_id: "w1", provider: "codex", model: "gpt-6[high]" },
      { workspace_id: "w1", provider: "codex", model: "gpt-6[high]" },
      {
        workspace_id: "w1",
        provider: "claude",
        model: "default",
        options: { thought_level: "high" },
      },
    ]);
  });
});

describe("file paths", () => {
  const worktree: Workspace = {
    ...workspace,
    id: "w2",
    kind: "worktree",
    path: "/repo/.paseo/worktrees/feat",
    branch: "feat",
  };
  const home: Workspace = { ...workspace, id: "w3", project_id: "p2", path: "/home/me/notes" };

  beforeEach(() => {
    daemon.methods.set("workspace.list", () => [workspace, worktree, home]);
    daemon.methods.set("fs.suggest", () => [{ path: "/home/me/code", name: "code", git: true }]);
    daemon.methods.set("file.read", () => ({ text: "x", size: 1, binary: false, mtime: 5 }));
    daemon.methods.set("file.list", () => [
      { name: "b.ts", path: "src/b.ts", kind: "file", size: 1, mtime: 5 },
    ]);
  });

  async function readAt(cwd: string, path: string): Promise<Json> {
    const c = client();
    await c.connect();
    await c.readFile(cwd, path);
    return calls("file.read").at(-1)!.params as Json;
  }

  it("makes the app's absolute, relative, dotted and ~ paths workspace-relative", async () => {
    // The file preview sends the workspace root as cwd and an absolute path.
    expect(await readAt("/repo", "/repo/src/a.ts")).toEqual({
      workspace_id: "w1",
      path: "src/a.ts",
    });
    // Outside the cwd's workspace it sends the filesystem root as cwd.
    expect(await readAt("/", "/repo/README.md")).toEqual({ workspace_id: "w1", path: "README.md" });
    // A worktree nested in the main checkout wins over the checkout.
    expect(await readAt("/", "/repo/.paseo/worktrees/feat/x.ts")).toEqual({
      workspace_id: "w2",
      path: "x.ts",
    });
    expect(await readAt("/repo", "./src/../.gitignore")).toEqual({
      workspace_id: "w1",
      path: ".gitignore",
    });
    expect(await readAt("/repo/", "src/a.ts")).toEqual({ workspace_id: "w1", path: "src/a.ts" });
    // Home-relative paths come with cwd "~" and resolve against the home fs.suggest browses.
    expect(await readAt("~", "~/notes/todo.md")).toEqual({ workspace_id: "w3", path: "todo.md" });
  });

  it("refuses paths outside every workspace without calling the daemon", async () => {
    const c = client();
    await c.connect();
    const err = await c.readFile("/", "/etc/passwd").catch((e: unknown) => e);
    expect(err).toBeInstanceOf(DaemonRpcError);
    expect((err as DaemonRpcError).code).toBe("forbidden");
    expect((err as Error).message).toContain("/etc/passwd");
    await expect(c.readFile("/repo", "../elsewhere/a.ts")).rejects.toThrow(
      /outside every workspace/,
    );
    expect(calls("file.read")).toHaveLength(0);
    const deleted = await c.deleteFileEntry({ cwd: "/", path: "/tmp/x" });
    expect(deleted.success).toBe(false);
    expect(deleted.error).toMatch(/outside every workspace/);
  });

  it("maps absolute paths for list, write, entry ops, observe and download tokens", async () => {
    daemon.methods.set("file.write", () => ({ path: "src/b.ts", size: 1 }));
    daemon.methods.set("fs.entry.create", (p) => ({ name: "n", path: p.path, kind: "file" }));
    daemon.methods.set("fs.entry.rename", (p) => ({ name: "n", path: p.to, kind: "file" }));
    daemon.methods.set("fs.entry.duplicate", () => ({ name: "n", path: "src/b copy.ts" }));
    daemon.methods.set("fs.entry.delete", () => ({ ok: true }));
    daemon.methods.set("file.download_token", () => ({
      token: "t",
      file_name: "b.ts",
      mime_type: "text/plain",
      size: 1,
    }));
    daemon.topics.set("fs.file", { snapshot: () => ({ text: "x", size: 1, binary: false }) });
    const c = client();
    await c.connect();
    await c.listDirectory("/repo", "/repo/src");
    expect(calls("file.list")[0].params).toEqual({ workspace_id: "w1", path: "src" });
    await c.listDirectory("/repo", "/repo");
    expect(calls("file.list")[1].params).toEqual({ workspace_id: "w1" });

    const written = await c.writeFile({
      cwd: "/repo",
      path: "/repo/src/b.ts",
      content: "x",
      expectedModifiedAt: new Date(5).toISOString(),
    });
    expect(written.status).toBe("written");
    expect(calls("file.write")[0].params).toMatchObject({ workspace_id: "w1", path: "src/b.ts" });

    const created = await c.createFileEntry({
      cwd: "/repo",
      parentPath: "/repo/src/",
      name: "n.ts",
      kind: "file",
    });
    expect(created.path).toBe("src/n.ts");
    const rootFile = await c.createFileEntry({
      cwd: "/repo",
      parentPath: ".",
      name: "top.ts",
      kind: "file",
    });
    expect(rootFile.path).toBe("top.ts");
    await c.renameFileEntry({ cwd: "/repo", path: "/repo/src/b.ts", name: "c.ts" });
    expect(calls("fs.entry.rename")[0].params).toEqual({
      workspace_id: "w1",
      path: "src/b.ts",
      to: "src/c.ts",
    });
    await c.duplicateFileEntry({ cwd: "/repo", path: "/repo/src/b.ts" });
    expect(calls("fs.entry.duplicate")[0].params).toEqual({ workspace_id: "w1", path: "src/b.ts" });
    await c.deleteFileEntry({ cwd: "/repo", path: "/repo/src/b.ts" });
    expect(calls("fs.entry.delete")[0].params).toEqual({ workspace_id: "w1", path: "src/b.ts" });

    const token = await c.requestDownloadToken("/repo", "/repo/src/b.ts");
    expect(token.token).toBe("t");
    expect(calls("file.download_token")[0].params).toEqual({
      workspace_id: "w1",
      path: "src/b.ts",
    });

    const sub = c.observeFile({ cwd: "/repo", path: "/repo/src/b.ts" });
    const first = await sub.ready;
    expect(first.initial).toMatchObject({ status: "ready", path: "/repo/src/b.ts" });
    const fsSub = daemon.received.find((m) => m.sub === "fs.file");
    expect(fsSub?.params).toEqual({ workspace_id: "w1", path: "src/b.ts" });
    sub.release();
  });
});

describe("permission wait", () => {
  const row = {
    agent_id: "a1",
    request_id: "r1",
    title: "Run ls",
    options: [{ id: "o-allow", name: "Allow", kind: "allow_once" }],
    item_id: "p1",
    created_at: 5,
  };

  it("resolves only after agent_permission_resolved has gone out", async () => {
    let pending: Json[] = [row];
    daemon.methods.set("agent.permissions", () => pending);
    daemon.methods.set("agent.permission.respond", () => {
      // Answered on the daemon; no agent upsert, so only the wait's refetch notices.
      pending = [];
      return { id: "p1", kind: "permission", done: true };
    });
    agents.upsert(agent("a1", "blocked"), { skipSend: true });
    const c = client();
    await c.connect();
    const resolved: Json[] = [];
    c.on("agent_permission_resolved", (m) => resolved.push((m as { payload: Json }).payload));
    const result = await c.respondToPermissionAndWait("a1", "r1", { behavior: "allow" }, 2000);
    expect(result).toEqual({ agentId: "a1", requestId: "r1", resolution: { behavior: "allow" } });
    expect(resolved.map((r) => r.requestId)).toEqual(["r1"]);
    expect(calls("agent.permission.respond")[0].params).toEqual({
      id: "a1",
      request_id: "r1",
      option_id: "o-allow",
    });
  });

  it("rejects when the permission is still pending at the timeout", async () => {
    daemon.methods.set("agent.permissions", () => [row]);
    daemon.methods.set("agent.permission.respond", () => null);
    agents.upsert(agent("a1", "blocked"), { skipSend: true });
    const c = client();
    await c.connect();
    const started = Date.now();
    await expect(
      c.respondToPermissionAndWait("a1", "r1", { behavior: "allow" }, 200),
    ).rejects.toThrow(/Timed out waiting for permission r1/);
    expect(Date.now() - started).toBeLessThan(1500);
  });
});

describe("inventory calls without other coverage", () => {
  it("observeHosts snapshots cluster members from the hosts topic and pushes changes", async () => {
    const hosts = new FakeCollection<{ id: string; name: string; reachable: boolean }>(
      daemon,
      "hosts",
    );
    hosts.upsert({ id: "host-a", name: "laptop", reachable: true }, { skipSend: true });
    hosts.upsert({ id: "host-b", name: "desktop", reachable: true }, { skipSend: true });
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage() !== null);
    const sub = c.observeHosts();
    const updates: Json[] = [];
    sub.subscribe({ snapshot: () => {}, update: (m) => updates.push(m as unknown as Json) });
    const first = await sub.ready;
    expect(first.self.serverId).toBe("host-a");
    expect(first.hosts.map((h) => [h.serverId, h.status])).toEqual([["host-b", "online"]]);
    hosts.upsert({ id: "host-b", name: "desktop", reachable: false });
    await until(() => updates.length > 0);
    const changed = updates.at(-1) as { type: string; payload: { directory: typeof first } };
    expect(changed.type).toBe("hosts.changed");
    expect(changed.payload.directory.hosts[0].status).toBe("offline");
    sub.release();
  });

  it("observeHosts without a hosts topic lists only this host", async () => {
    const c = client();
    await c.connect();
    const first = await c.observeHosts().ready;
    expect(first.hosts).toEqual([]);
    expect(calls("host.list")).toHaveLength(0);
  });

  it("checkoutCommit, checkoutPush and checkoutPull call git with the workspace", async () => {
    daemon.methods.set("git.commit", () => ({ sha: "abc" }));
    daemon.methods.set("git.push", () => {
      throw new FakeError("conflict", "rejected: non-fast-forward");
    });
    daemon.methods.set("git.pull", () => ({ output: "" }));
    const c = client();
    await c.connect();
    const committed = await c.checkoutCommit("/repo", { message: "msg" });
    expect(committed).toMatchObject({ cwd: "/repo", success: true, error: null });
    expect(calls("git.commit")[0].params).toEqual({
      workspace_id: "w1",
      message: "msg",
      all: true,
    });
    const pushed = await c.checkoutPush("/repo");
    expect(pushed.success).toBe(false);
    expect(pushed.error?.message).toContain("non-fast-forward");
    expect((await c.checkoutPull("/repo")).success).toBe(true);
    expect(calls("git.pull")[0].params).toEqual({ workspace_id: "w1" });
  });

  it("subscribeConnectionStatus reports the current state then reconnects; lastError says why", async () => {
    const c = client();
    await c.connect();
    const seen: string[] = [];
    const off = c.subscribeConnectionStatus((s) => seen.push(s.status));
    expect(seen).toEqual(["connected"]);
    daemon.dropClients();
    await until(() => seen.length >= 3 && seen.at(-1) === "connected");
    expect(seen.slice(1, -1)).not.toContain("connected");
    off();
    expect(c.lastError).toBeNull();

    const bad = client({ password: "nope" });
    await bad.connect().catch(() => undefined);
    expect(bad.lastError).toBeTruthy();
  });

  it("sends agent_attention_required for a new attention item on a known agent", async () => {
    agents.upsert(agent("a1"), { skipSend: true });
    const c = client();
    await c.connect();
    // The attention and agents mirrors live while a workspaces feed is open.
    const feed = c.observeWorkspaces({});
    await feed.ready;
    const events: Json[] = [];
    c.on("agent_attention_required", (m) => events.push((m as { payload: Json }).payload));
    attention.upsert({
      id: "at1",
      kind: "agent_finished",
      target: "a1",
      workspace_id: "w1",
      title: "done",
      created_at: 7,
    });
    await until(() => events.length === 1);
    expect(events[0]).toMatchObject({ agentId: "a1", reason: "finished", shouldNotify: false });
    feed.release();
  });

  it("cancelDictationStream cancels the daemon session and forgets the stream", async () => {
    daemon.methods.set("dictation.start", () => ({ session: "d1", channel: 7 }));
    daemon.methods.set("dictation.cancel", () => ({ ok: true }));
    const c = client();
    await c.connect();
    await c.startDictationStream("x", "audio/webm");
    c.cancelDictationStream("x");
    await until(() => calls("dictation.cancel").length === 1);
    expect(calls("dictation.cancel")[0].params).toEqual({ session: "d1" });
    expect(() => c.sendDictationStreamChunk("x", 0, "AA==", "audio/webm")).toThrow(/No dictation/);
    // Cancelling an unknown stream is a no-op.
    c.cancelDictationStream("missing");
  });

  it("listTerminals and createTerminal map to terminal.list / terminal.create", async () => {
    const t: Terminal = {
      id: "t1",
      workspace_id: "w1",
      title: "shell",
      cols: 80,
      rows: 24,
      running: true,
      created_at: 1,
    };
    daemon.methods.set("terminal.list", () => [t]);
    daemon.methods.set("terminal.create", () => t);
    const c = client();
    await c.connect();
    const listed = await c.listTerminals("/repo");
    expect(calls("terminal.list")[0].params).toEqual({ workspace_id: "w1" });
    expect(listed.terminals.map((x) => x.id)).toEqual(["t1"]);
    const created = await c.createTerminal("/repo", "shell", undefined, {
      size: { rows: 24, cols: 80 },
    });
    expect(created.terminal?.id).toBe("t1");
    expect(calls("terminal.create")[0].params).toEqual({
      workspace_id: "w1",
      title: "shell",
      cols: 80,
      rows: 24,
    });
  });

  it("answers a cursor from another epoch with the tail and staleCursor", async () => {
    const timeline = new FakeCollection<TimelineItem>(daemon, "agent.timeline", { id: "a1" });
    daemon.methods.set("agent.timeline.page", () => ({
      items: [...timeline.items.values()],
      has_more: false,
    }));
    daemon.methods.set("agent.permissions", () => []);
    agents.upsert(agent("a1"), { skipSend: true });
    timeline.upsert(
      {
        id: "u1",
        agent_id: "a1",
        index: 0,
        kind: "user_message",
        data: { text: "hi" },
        done: true,
        created_at: 5,
      },
      { skipSend: true },
    );
    const c = client();
    await c.connect();
    const page = await c.fetchAgentTimeline("a1", {
      direction: "after",
      cursor: { epoch: "old-epoch", seq: 99 },
    });
    expect(page.staleCursor).toBe(true);
    expect(page.reset).toBe(true);
    expect(page.direction).toBe("tail");
    expect(page.epoch).not.toBe("old-epoch");
    expect(page.entries.map((e) => (e.item as { text?: string }).text)).toEqual(["hi"]);
  });
});

function isAgentsSub(m: Json): boolean {
  return m.sub === "agents";
}

function isSlowCall(m: Json): boolean {
  return m.call === "slow";
}

function isHello(m: Json): boolean {
  return Boolean(m.hello);
}

function isHostInfoCall(m: Json): boolean {
  return m.call === "host.info";
}

describe("cluster failover", () => {
  let member: FakeDaemon;

  beforeEach(async () => {
    member = new FakeDaemon();
    await member.start();
    member.hostId = "host-b";
    member.token = daemon.token;
    daemon.cluster = "c1";
    member.cluster = "c1";
    const hosts = () => [
      { id: "host-a", name: "laptop", address: daemon.url, reachable: true, hops: 0 },
      // Advertised without `ws://` and `/ws`, as `[cluster] address` may be.
      { id: "host-b", name: "server", address: member.url.slice(5, -3), reachable: true, hops: 1 },
      { id: "host-c", name: "gone", address: "127.0.0.1:1", reachable: false },
    ];
    daemon.methods.set("host.list", hosts);
    member.methods.set("host.list", hosts);
    const memberAgents = new FakeCollection<Agent>(member, "agents");
    expect(memberAgents.items.size).toBe(0);
    member.methods.set("host.info", (_p, msg) => {
      // The entry host is down, so a call routed to it fails.
      if (msg.host === "host-a") throw new FakeError("unavailable", "host-a unreachable");
      return { id: "host-b", name: "server", version: "0", protocol: 1, capabilities: [] };
    });
  });

  afterEach(async () => {
    await member.stop();
  });

  it("moves to another member when the entry host drops, routes to the entry, then returns", async () => {
    const conn = new Connection({
      url: daemon.url,
      token: daemon.token,
      transportFactory: createWebSocketTransportFactory(defaultWebSocketFactory),
      reconnect: { baseDelayMs: 10, maxDelayMs: 20 },
      liveness: false,
      failover: { afterAttempts: 2, returnProbeMs: 30 },
    });
    try {
      await conn.connect();
      expect(conn.getState()).toEqual({ status: "connected", host: "host-a", entryHost: "host-a" });
      await until(() => conn.failoverUrls.length === 1);
      expect(conn.failoverUrls).toEqual([member.url]);

      const sub = conn.subscribe("agents", {}, { snapshot: () => {} });
      await until(() => daemon.subscribers("agents") === 1);
      daemon.down = true;
      daemon.dropClients();
      await until(() => (conn.getState() as { host?: string }).host === "host-b");
      expect(conn.getState()).toEqual({ status: "connected", host: "host-b", entryHost: "host-a" });

      // Unhosted messages still mean the entry host, routed through the member.
      await until(() => member.received.some(isAgentsSub));
      expect(member.received.find(isAgentsSub)?.host).toBe("host-a");
      member.methods.set("echo", () => ({ ok: true }));
      await conn.call("echo", {});
      await conn.call("echo", {}, { host: "host-b" });
      expect(member.received.filter((m) => m.call === "echo").map((m) => m.host)).toEqual([
        "host-a",
        "host-b",
      ]);

      // The entry host comes back: the probe finds it and the socket moves back.
      const hellos = daemon.received.filter((m) => m.hello).length;
      daemon.down = false;
      await until(() => (conn.getState() as { host?: string }).host === "host-a");
      expect(daemon.received.filter((m) => m.hello).length).toBeGreaterThan(hellos);
      await until(() => daemon.received.filter(isAgentsSub).length === 2);
      expect(daemon.received.findLast(isAgentsSub)?.host).toBeUndefined();
      sub.close();
    } finally {
      conn.close();
    }
  });

  it("waits for in-flight calls before switching back to the entry host", async () => {
    const conn = new Connection({
      url: daemon.url,
      token: daemon.token,
      transportFactory: createWebSocketTransportFactory(defaultWebSocketFactory),
      reconnect: { baseDelayMs: 10, maxDelayMs: 20 },
      liveness: false,
      failover: { afterAttempts: 2, returnProbeMs: 30 },
    });
    try {
      await conn.connect();
      await until(() => conn.failoverUrls.length === 1);
      daemon.down = true;
      daemon.dropClients();
      await until(() => (conn.getState() as { host?: string }).host === "host-b");

      let release = () => {};
      member.methods.set(
        "slow",
        () => new Promise((resolve) => (release = () => resolve({ done: true }))),
      );
      const slow = conn.call("slow", {});
      await until(() => member.received.some(isSlowCall));

      // The entry host answers a probe while the call is in flight: stay on the member.
      const hellos = daemon.received.filter(isHello).length;
      daemon.down = false;
      await until(() => daemon.received.filter(isHello).length > hellos);
      await new Promise((r) => setTimeout(r, 50));
      expect((conn.getState() as { host?: string }).host).toBe("host-b");

      release();
      await expect(slow).resolves.toEqual({ done: true });
      await until(() => (conn.getState() as { host?: string }).host === "host-a");
    } finally {
      conn.close();
    }
  });

  it("does not fail over outside a cluster or when turned off", async () => {
    daemon.cluster = undefined;
    const conn = new Connection({
      url: daemon.url,
      token: daemon.token,
      transportFactory: createWebSocketTransportFactory(defaultWebSocketFactory),
      liveness: false,
    });
    try {
      await conn.connect();
      await conn.call("host.info", {});
      expect(calls("host.list")).toHaveLength(0);
      expect(conn.failoverUrls).toEqual([]);
    } finally {
      conn.close();
    }
  });

  it("keeps the entry host's server_info while failed over", async () => {
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.serverId).toBe("host-a");
    await until(() => calls("host.list").length === 1);
    await new Promise((r) => setTimeout(r, 20));
    daemon.down = true;
    daemon.dropClients();
    await until(() => (c.getConnectionState() as { host?: string }).host === "host-b", 5000);
    await until(() => member.received.some(isHostInfoCall));
    await new Promise((r) => setTimeout(r, 20));
    expect(c.getLastServerInfoMessage()?.serverId).toBe("host-a");
  });
});
