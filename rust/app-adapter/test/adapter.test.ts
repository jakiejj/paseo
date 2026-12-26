import { isLocalDaemonUrl } from "../src/inflate";
import { afterEach, beforeEach, describe, expect, expectTypeOf, it } from "vitest";
import {
  DaemonAuthenticationError,
  DaemonClient,
  DictationStreamError,
  type ImplementedClientMethod,
  ProjectAddError,
} from "../src/daemon-client";
import type { DaemonClientsSnapshot } from "@getpaseo/protocol/daemon-clients";
import type { DaemonPermission } from "@getpaseo/protocol/messages";
import { Connection, deviceKindOf } from "../src/connection";
import { DaemonRpcError } from "../src/errors";
import {
  createWebSocketTransportFactory,
  defaultWebSocketFactory,
} from "../src/websocket-transport";
import { createHostChannelTransport } from "../src/hosts";
import { OLD_CLIENT_METHODS } from "../src/old-methods";
import type { OldDaemonClient } from "../src/old-client";
import {
  ARCHIVE_HEAD_LIMIT,
  ArchivedAgentHead,
  ArchivedWorkspaceHead,
  createPaseoApi,
} from "../src/index";
import { getParentAddressFromLabels } from "@getpaseo/protocol/agent-labels";
import { toAgentSnapshot, toModes, toProjectDescriptor, toWorkspaceDescriptor } from "../src/map";
import {
  type Agent,
  FRAME_END,
  type Project,
  type Workspace,
  type WorkspaceSetup,
} from "../src/wire";
import { FakeCollection, FakeDaemon, FakeError, type Json, until } from "./fake-server";

const project: Project = {
  id: "p1",
  path: "/repo",
  name: "repo",
  jj: { colocated: true },
  created_at: 1,
};
const workspace: Workspace = {
  id: "w1",
  project_id: "p1",
  kind: "main",
  path: "/repo",
  title: "repo",
  jj: { name: "default", colocated: true },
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

function wasCancelled(request: Json): boolean {
  return daemon.received.some((message) => message.cancel === request.id);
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
    machine_kind: "mini",
    version: "0.0.0-test",
    protocol: 1,
    capabilities: [
      "dictation",
      "native_file_targets",
      "attention_mark_read",
      "agent_directory_live",
      "project_config_edit",
      "project_rename",
      "project_icon",
      "workspace_mark_unread",
      "project_suggestions",
      "terminal_create_cwd",
      "terminal_session_commands",
      "terminal_palette",
      "project_clone_github",
    ],
  }));
  daemon.methods.set("workspace.list", () => [workspace]);
  daemon.methods.set("project.list", () => [project]);
  // The app holds the workspaces topic in its own store, so the adapter looks workspaces up.
  daemon.methods.set("workspace.get", (p, msg) => {
    const listed = daemon.methods.get("workspace.list")?.(p, msg, () => {}) as Workspace[];
    const found = listed.find((w) => w.id === p.id);
    if (!found) throw new FakeError("not_found", `no workspace ${String(p.id)}`);
    return found;
  });
  new FakeCollection<Project>(daemon, "projects").upsert(project, { skipSend: true });
  new FakeCollection<Workspace>(daemon, "workspaces").upsert(workspace, { skipSend: true });
  agents = new FakeCollection<Agent>(daemon, "agents");
  // The app holds the agents topic in its own store; the adapter reads agents with calls.
  daemon.methods.set("agent.list", () => [...agents.items.values()]);
  daemon.methods.set("agent.get", (p) => {
    const found = agents.items.get(String(p.id));
    if (!found) throw new FakeError("not_found", `no agent ${String(p.id)}`);
    return found;
  });
});

afterEach(async () => {
  for (const c of clients.splice(0)) await c.close();
  await daemon.stop();
});

describe("modes", () => {
  it("keeps an unattended mode's icon and color tier for the app", () => {
    expect(
      toModes([
        { id: "default", name: "Default" },
        {
          id: "full-access",
          name: "Full access",
          description: "Approve tool requests without asking.",
          is_default: true,
          icon: "ShieldOff",
          color_tier: "dangerous",
          is_unattended: true,
        },
      ]),
    ).toEqual([
      { id: "default", label: "Default" },
      {
        id: "full-access",
        label: "Full access",
        description: "Approve tool requests without asking.",
        icon: "ShieldOff",
        colorTier: "dangerous",
        isUnattended: true,
      },
    ]);
  });
});

describe("connection", () => {
  it("maps GitHub references for both composer search methods", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.1.0",
      protocol: 1,
      capabilities: ["github.search"],
    }));
    daemon.methods.set("forge.search", () => [
      {
        kind: "change_request",
        number: 42,
        title: "Add login",
        url: "https://github.com/acme/app/pull/42",
        state: "OPEN",
        labels: [],
        head_ref_name: "feat/login",
      },
    ]);
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage() !== null);
    expect(c.getLastServerInfoMessage()?.features?.forgeSearch).toBe(true);
    const query = { cwd: workspace.path, query: "login" };
    const native = await c.searchForge(query, "rid");
    expect(native).toMatchObject({
      requestId: "rid",
      items: [{ kind: "change_request", body: null, headRefName: "feat/login" }],
    });
    const legacy = await c.searchGitHub({ ...query, kinds: ["github-pr"] });
    expect(legacy.items[0]).toMatchObject({ kind: "pr" });
    expect(calls("forge.search")[1].params).toMatchObject({
      workspace: workspace.id,
      query: "login",
      kinds: ["change_request"],
    });
  });
  it("avoids reference calls on hosts without GitHub search", async () => {
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage() !== null);
    await expect(c.searchForge({ cwd: workspace.path, query: "" })).rejects.toThrow();
    expect(calls("forge.search")).toHaveLength(0);
  });

  it("sends hello, maps welcome and host.info to server_info", async () => {
    const c = client();
    const statuses: unknown[] = [];
    c.on("status", (m) => statuses.push(m));
    await c.connect();
    await until(() => c.getLastServerInfoMessage() !== null);
    const info = c.getLastServerInfoMessage()!;
    expect(info.serverId).toBe("host-a");
    expect(info.hostname).toBe("laptop");
    expect(info.machineKind).toBe("mini");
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
    // The daemon is on loopback: a local connection offers no frame codec.
    expect(hello.hello).toMatchObject({ protocol: 1, codecs: [] });
    // This fake picks no codec unless told to, so frames stay plain.
    expect(daemon.negotiated).toEqual([undefined]);
  });

  it("sends the app's device in the hello, for the Devices view and message origins", async () => {
    const c = client({
      clientId: "cid_phone",
      clientType: "mobile",
      appVersion: "0.20.0",
      clientInfo: {
        appKind: "mobile",
        platform: "ios",
        name: "Mo's iPhone",
        osName: "iOS",
        deviceModel: "iPhone",
      },
    });
    await c.connect();
    const hello = daemon.received.find((m) => m.hello) as { hello: Json };
    expect(hello.hello).toMatchObject({
      client_id: "cid_phone",
      client_type: "mobile",
      app_version: "0.20.0",
      client_info: {
        name: "Mo's iPhone",
        appKind: "mobile",
        platform: "ios",
        osName: "iOS",
        deviceModel: "iPhone",
        kind: "ios",
      },
    });
  });

  it("names the device kind from the app's identity, and none for an unknown one", () => {
    expect(deviceKindOf({ clientType: "browser", clientInfo: { appKind: "desktop" } })).toBe(
      "desktop",
    );
    expect(deviceKindOf({ clientType: "browser", clientInfo: { appKind: "web" } })).toBe("web");
    expect(deviceKindOf({ clientInfo: { appKind: "mobile", platform: "android" } })).toBe(
      "android",
    );
    expect(deviceKindOf({ clientType: "cli" })).toBe("cli");
    expect(deviceKindOf({ clientInfo: { appKind: "mobile", platform: "unknown" } })).toBe(
      undefined,
    );
  });

  it("sends no device for a client that describes none", async () => {
    const c = client();
    await c.connect();
    const hello = daemon.received.find((m) => m.hello) as { hello: Json };
    expect(hello.hello.client_info).toBeUndefined();
    expect(hello.hello.client_id).toBe("test");
  });

  it("keeps the hello to codec names when the app passes its native codec objects", async () => {
    // The app hands `frameCodecs` FrameCodec objects. JSON turns them into objects, which the
    // daemon rejects as "expected hello" and every host goes offline.
    const nativeCodec = {
      id: "deflate-raw",
      encode: (b: Uint8Array) => b,
      decode: (b: Uint8Array) => b,
    };
    // @ts-expect-error The adapter accepts wire codec names, not TypeScript codec objects.
    const c = client({ frameCodecs: [nativeCodec] });
    await c.connect();
    const hello = daemon.received.find((m) => m.hello) as {
      hello: { codecs: unknown[] };
    };
    expect(hello.hello.codecs).toEqual([]);
    expect(daemon.negotiated).toEqual([undefined]);
  });

  it("labels the entry host with its revision when the build has one", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.1.0",
      revision: "8ca0ae2b8",
      protocol: 1,
      capabilities: [],
    }));
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage() !== null);
    const info = c.getLastServerInfoMessage()!;
    expect(info.version).toBe("0.1.0");
    expect(info.versionLabel).toBe("0.1.0-8ca0ae2b8");
  });

  it("shows the host's own build label when host.info carries one", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.1.0",
      revision: "c8c76e54f",
      version_label: "2612140748-c8c76e54",
      protocol: 1,
      capabilities: [],
    }));
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage() !== null);
    expect(c.getLastServerInfoMessage()!.versionLabel).toBe("2612140748-c8c76e54");
  });

  it("labels the entry host with the plain version when the build has no revision", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.1.0",
      protocol: 1,
      capabilities: [],
    }));
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage() !== null);
    expect(c.getLastServerInfoMessage()!.versionLabel).toBe("0.1.0");
  });

  it("labels a routed member from its own host.info, through the entry host", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-b",
      name: "box",
      version: "0.1.0",
      revision: "8ca0ae2b8",
      protocol: 1,
      capabilities: [],
    }));
    const origin = client();
    await origin.connect();
    const routed = client({
      transportFactory: createHostChannelTransport(origin, "host-b", "test", null),
    });
    await routed.connect();
    await until(() => routed.getLastServerInfoMessage() !== null);
    expect(routed.getLastServerInfoMessage()!.versionLabel).toBe("0.1.0-8ca0ae2b8");
  });

  it("reads automatic project icons by id or active workspace cwd", async () => {
    daemon.methods.set("project.icon", () => ({ icon: { data: "YQ==", mime_type: "image/png" } }));
    const c = client();
    await c.connect();
    const icon = { data: "YQ==", mimeType: "image/png" };
    expect(c.getLastServerInfoMessage()?.features?.projectCustomIcon).toBeFalsy();
    expect(await c.getProjectIcon("p1", "by-id")).toEqual({
      projectId: "p1",
      requestId: "by-id",
      icon,
      error: null,
    });
    expect(calls("workspace.list")).toHaveLength(0);
    expect(await c.requestProjectIcon("/repo/", "by-path")).toEqual({
      cwd: "/repo/",
      requestId: "by-path",
      icon,
      error: null,
    });
    expect((await c.requestProjectIcon("/unknown")).icon).toBeNull();
    expect(calls("project.icon").map((m) => m.params)).toEqual([{ id: "p1" }, { id: "p1" }]);
    daemon.methods.set("project.icon", () => ({ icon: null }));
    expect((await c.getProjectIcon("p1")).icon).toBeNull();
  });

  it("skips project icons on older hosts without a machine kind or icon capability", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "box",
      version: "0.1.0",
      protocol: 1,
      capabilities: [],
    }));
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.machineKind).toBeUndefined();
    expect((await c.getProjectIcon("p1")).icon).toBeNull();
    expect((await c.requestProjectIcon("/repo")).icon).toBeNull();
    expect(calls("project.icon")).toHaveLength(0);
  });

  it("rejects a wrong token as an auth failure", async () => {
    const c = client({ password: "nope" });
    await expect(c.connect()).rejects.toBeInstanceOf(DaemonAuthenticationError);
    expect(c.authFailureReason).toBe("incorrect_password");
    expect(c.helloRejection?.reason).toBe("incorrect_password");
  });

  it("keeps the connection on a password change and signs in with the new one next time", async () => {
    const c = client({ reconnect: { baseDelayMs: 10, maxDelayMs: 10 } });
    const hellos = () => daemon.received.filter((m) => m.hello).length;
    await c.connect();
    daemon.token = "changed";
    c.setPassword("changed");
    expect(c.getConnectionState().status).toBe("connected");
    expect(hellos()).toBe(1);

    daemon.dropClients();
    await until(() => hellos() === 2 && c.getConnectionState().status === "connected");
    expect(c.authFailureReason).toBeNull();
  });

  // TS #14910.
  it("reports a missing connection instead of a missing host feature", async () => {
    const c = client({ reconnect: { enabled: false } });
    const gated = () => c.refreshProvidersSnapshot({ cwd: "/repo" });
    const offline = { code: "DAEMON_CONNECTION_LOST" };
    await expect(gated()).rejects.toMatchObject(offline);
    await expect(c.getMcpServerStatus()).rejects.toMatchObject(offline);
    expect(() => c.hostFeatures()).toThrow("Transport not connected");

    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.1.0",
      protocol: 1,
      capabilities: [],
    }));
    await c.connect();
    await expect(gated()).rejects.toMatchObject({ code: "unsupported" });
    expect(c.hostFeatures()).toEqual(c.getLastServerInfoMessage()?.features);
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

  // TS #12990: a stale local credential falls back to the explicit password, once.
  it("retries with the password once when the local credential is rejected", async () => {
    let reads = 0;
    const c = client({
      reconnect: { enabled: false },
      localCredential: async () => {
        reads += 1;
        return "stale";
      },
    });
    await c.connect();
    expect(c.getConnectionState().status).toBe("connected");
    expect(reads).toBe(1);
    expect(daemon.received.filter((m) => m.hello)).toHaveLength(2);
    expect(c.helloRejection).toBeNull();
  });

  it("stops after the password fallback is rejected too", async () => {
    let reads = 0;
    const c = client({
      password: "nope",
      localCredential: () => {
        reads += 1;
        return "stale";
      },
    });
    await expect(c.connect()).rejects.toBeInstanceOf(DaemonAuthenticationError);
    expect(c.authFailureReason).toBe("incorrect_password");
    expect(daemon.received.filter((m) => m.hello)).toHaveLength(2);
    expect(reads).toBe(1);
    expect(c.getConnectionState().status).toBe("disconnected");
  });

  it("stops on a rejected local credential with no password to fall back to", async () => {
    const c = client({ password: undefined, localCredential: () => "stale" });
    await expect(c.connect()).rejects.toBeInstanceOf(DaemonAuthenticationError);
    expect(c.authFailureReason).toBe("incorrect_password");
    expect(daemon.received.filter((m) => m.hello)).toHaveLength(1);
  });

  it("treats a 4003 close (token revoked) as an auth failure and stops reconnecting", async () => {
    const c = client();
    await c.connect();
    daemon.closeClients(4003, "token revoked");
    await until(() => c.authFailureReason !== null);
    expect(c.authFailureReason).toBe("incorrect_password");
    expect(c.helloRejection?.reason).toBe("incorrect_password");
    await new Promise((r) => setTimeout(r, 100));
    expect(c.getConnectionState().status).toBe("disconnected");
  });
});

describe("access accounts", () => {
  const owner = { id: "owner", service: false, label: "Owner", avatarRevision: null };

  it("exposes access through the SDK and releases its directory listener", async () => {
    const status = { policy: { mode: "protected" }, currentAccount: owner };
    const directory = { accounts: [owner] };
    const invitation = { id: "inv_1" };
    daemon.methods.set("access.status.get", () => status);
    daemon.methods.set("access.accounts.list", () => directory);
    daemon.topics.set("access.accounts", { snapshot: () => directory });
    daemon.methods.set("access.account.update", (p) => ({ account: { ...owner, label: p.label } }));
    for (const kind of ["account", "credential", "invitation"]) {
      daemon.methods.set(`access.${kind}.revoke`, () => ({ revoked: true }));
    }
    daemon.methods.set("access.invitation.create", () => ({ invitation, token: "secret" }));
    daemon.methods.set("access.invitation.list", () => ({ invitations: [invitation] }));
    daemon.methods.set("daemon.clients.list", () => ({ sessions: [] }));
    daemon.methods.set("access.session.evict", () => ({ evicted: 1 }));
    daemon.methods.set("access.session.set_scope", (p) => ({ ...p, updated: true }));
    const c = client();
    await c.connect();
    const api = createPaseoApi(c);
    const { access } = api;
    expect(await access.status()).toEqual(status);
    expect(await access.accounts.list()).toEqual(directory);
    const heard: unknown[] = [];
    const stop = access.accounts.observe((value) => heard.push(value));
    await until(() => heard.length === 1);
    daemon.publish("access.accounts", {}, { accounts: [] });
    await until(() => heard.length === 2);
    stop();
    daemon.publish("access.accounts", {}, directory);
    expect(await access.accounts.update("owner", { label: "Mo" })).toEqual({
      ...owner,
      label: "Mo",
    });
    expect(heard).toEqual([directory, { accounts: [] }]);
    expect(await access.accounts.revoke("acc")).toEqual({ revoked: true });
    expect(await access.credentials.revoke("cred")).toEqual({ revoked: true });
    expect(
      await access.invitations.create({ targetKind: "existing_account", targetAccountId: "owner" }),
    ).toEqual({ invitation, token: "secret" });
    expect(await access.invitations.list()).toEqual([invitation]);
    expect(await access.invitations.revoke("inv_1")).toEqual({ revoked: true });
    expect(await access.sessions.list()).toEqual([]);
    expect(await access.sessions.evict({ sessionId: "7" })).toEqual({ evicted: 1 });
    const scope = { workspaceIds: ["w"] };
    expect(await access.sessions.setScope("7", scope)).toEqual({
      sessionId: "7",
      updated: true,
      scope,
    });
    expect(calls("access.session.set_scope")[0].params).toEqual({ sessionId: "7", scope });
    expect(await c.setAccessSessionScope("8", null, "r")).toEqual({
      requestId: "r",
      sessionId: "8",
      scope: null,
      updated: true,
    });
    await api.dispose();
  });

  it("maps each access call to the RS method with the TS payload", async () => {
    daemon.methods.set("access.status.get", () => ({
      policy: { mode: "protected", relayRequiresAuth: true, updatedAt: "2026-01-01T00:00:00.000Z" },
      currentAccount: { ...owner, permissions: ["daemon.read"] },
    }));
    daemon.methods.set("access.accounts.list", () => ({ accounts: [owner], invitations: [] }));
    daemon.methods.set("access.account.update", (p) => ({ account: { ...owner, label: p.label } }));
    daemon.methods.set("access.account.revoke", (p) => ({ accountId: p.accountId, revoked: true }));
    daemon.methods.set("access.credential.revoke", (p) => ({
      credentialId: p.credentialId,
      revoked: true,
    }));
    daemon.methods.set("access.session.evict", () => ({ evicted: 1 }));
    daemon.methods.set("access.account.avatar.set", (p) => ({
      accountId: p.accountId ?? "owner",
      avatarRevision: "custom:abc",
    }));
    daemon.methods.set("access.account.avatar.get", (p) => ({
      accountId: p.accountId,
      avatarRevision: null,
      avatar: null,
    }));
    const c = client();
    await c.connect();

    const status = await c.getAccessStatus("r1");
    expect(status).toMatchObject({ requestId: "r1", currentAccount: { id: "owner" } });
    expect(await c.listAccessAccounts()).toEqual({ accounts: [owner], invitations: [] });
    const updated = await c.updateAccessAccount({ accountId: "acc_1", label: "Mo" });
    expect(updated.account.label).toBe("Mo");
    expect(calls("access.account.update")[0].params).toEqual({ accountId: "acc_1", label: "Mo" });
    expect(await c.revokeAccessAccount("acc_1")).toMatchObject({
      accountId: "acc_1",
      revoked: true,
    });
    expect(await c.revokeAccessCredential("tok_1")).toMatchObject({ credentialId: "tok_1" });
    expect(await c.evictAccessSessions({ sessionId: "7" })).toMatchObject({ evicted: 1 });
    expect(calls("access.session.evict")[0].params).toEqual({ sessionId: "7" });
    await c.evictAccessSessions({ accountId: "acc_1" });
    expect(calls("access.session.evict")[1].params).toEqual({ accountId: "acc_1" });
    const upload = { type: "upload" as const, data: "AAAA" };
    expect(await c.setAccessAccountAvatar({ source: upload })).toMatchObject({
      accountId: "owner",
      avatarRevision: "custom:abc",
    });
    expect(calls("access.account.avatar.set")[0].params).toEqual({ source: upload });
    expect(await c.getAccessAccountAvatar("acc_1")).toMatchObject({ avatar: null });
    const { accounts } = createPaseoApi(c).access;
    expect(await accounts.getAvatar("acc_1")).toMatchObject({ avatar: null });
    expect(await accounts.setAvatar({ source: upload })).toMatchObject({
      avatarRevision: "custom:abc",
    });
  });

  it("maps the Hub's external accounts and the policy to the RS methods", async () => {
    const policy = {
      mode: "protected",
      relayRequiresAuth: true,
      updatedAt: "2026-01-01T00:00:00.000Z",
    };
    daemon.methods.set("access.account.upsert_external", (p) => ({
      account: { id: "acc_ada", service: false, label: p.label, avatarRevision: null },
    }));
    daemon.methods.set("access.policy.set", () => ({
      policy,
      enrolledCredentialId: null,
      disconnectedSessionCount: 0,
    }));
    const c = client();
    await c.connect();

    const input = {
      provider: "paseo-hub",
      subject: "usr_ada",
      label: "Ada",
      permissions: ["workspace.read" as const],
      metadata: { team: "core" },
    };
    expect(await c.upsertExternalAccessAccount(input, "r1")).toEqual({
      requestId: "r1",
      account: { id: "acc_ada", service: false, label: "Ada", avatarRevision: null },
    });
    expect(calls("access.account.upsert_external")[0].params).toEqual(input);
    expect(await c.setAccessPolicy({ mode: "protected" }, "r2")).toEqual({
      requestId: "r2",
      policy,
      enrolledCredentialId: null,
      disconnectedSessionCount: 0,
    });
    expect(calls("access.policy.set")[0].params).toEqual({ mode: "protected" });
    // The SDK's access section maps to the same methods.
    const api = createPaseoApi(c);
    expect(await api.access.accounts.upsertExternal(input)).toMatchObject({ id: "acc_ada" });
    expect(await api.access.setPolicy({ relayRequiresAuth: true })).toEqual(policy);
    expect(calls("access.policy.set")[1].params).toEqual({ relayRequiresAuth: true });
    await api.dispose();
  });

  it("observes the directory: the list, then an access.accounts.changed update", async () => {
    daemon.topics.set("access.accounts", { snapshot: () => ({ accounts: [owner] }) });
    const c = client();
    await c.connect();
    const heard: unknown[] = [];
    const updates: Json[] = [];
    const sub = c.observeAccessAccounts((snapshot) => heard.push(snapshot));
    sub.subscribe({ snapshot: () => {}, update: (m) => updates.push(m as Json) });
    await until(() => heard.length === 1);
    expect(heard[0]).toEqual({ accounts: [owner] });
    const renamed = { ...owner, label: "Mo" };
    daemon.publish("access.accounts", {}, { accounts: [renamed] });
    await until(() => updates.length === 1);
    expect(updates[0]).toMatchObject({
      type: "access.accounts.changed",
      payload: { subscriptionId: "access.accounts", accounts: [renamed] },
    });
    expect(heard[1]).toEqual({ accounts: [renamed] });
    await sub.release();
  });

  it("maps the invitation calls", async () => {
    const invitation = {
      id: "inv_1",
      targetKind: "new_account",
      targetAccountId: null,
      targetLabel: "Guest",
      targetPermissions: ["daemon.read"],
      expiresAt: "2026-01-02T00:00:00.000Z",
      createdByAccountId: "owner",
      createdAt: "2026-01-01T00:00:00.000Z",
    };
    daemon.methods.set("access.invitation.create", () => ({ invitation, token: "paseo_inv_x" }));
    daemon.methods.set("access.invitation.list", () => ({ invitations: [invitation] }));
    daemon.methods.set("access.invitation.revoke", (p) => ({
      invitationId: p.invitationId,
      revoked: true,
    }));
    const c = client();
    await c.connect();
    const created = await c.createAccessInvitation(
      { targetKind: "new_account", targetLabel: "Guest", targetPermissions: ["daemon.read"] },
      "r2",
    );
    expect(created).toEqual({ requestId: "r2", invitation, token: "paseo_inv_x" });
    expect(calls("access.invitation.create")[0].params).toEqual({
      targetKind: "new_account",
      targetLabel: "Guest",
      targetPermissions: ["daemon.read"],
    });
    expect((await c.listAccessInvitations()).invitations).toEqual([invitation]);
    expect(await c.revokeAccessInvitation("inv_1")).toMatchObject({
      invitationId: "inv_1",
      revoked: true,
    });
  });

  it("redeems an invite with a token it chose, once, and exposes the token", async () => {
    daemon.invites.add("paseo_inv_ok");
    let consumed = 0;
    const c = client({
      password: undefined,
      invite: "paseo_inv_ok",
      onInviteConsumed: () => {
        consumed += 1;
      },
    });
    await c.connect();
    expect(c.inviteToken).toMatch(/^psk_[0-9a-f]{48}$/);
    const hellos = (): Json[] => daemon.received.flatMap((m) => (m.hello ? [m.hello as Json] : []));
    expect(hellos()[0]).toMatchObject({ invite: "paseo_inv_ok", token: c.inviteToken });
    expect(consumed).toBe(1);
    // A reconnect authenticates with the token alone.
    daemon.dropClients();
    await until(() => hellos().length === 2);
    await until(() => c.getConnectionState().status === "connected");
    const again = hellos()[1];
    expect(again.invite).toBeUndefined();
    expect(consumed).toBe(1);
  });

  it("reports a refused invite with the TS hello rejection reason", async () => {
    const c = client({ password: undefined, invite: "paseo_inv_used" });
    await expect(c.connect()).rejects.toThrow();
    expect(c.helloRejection?.reason).toBe("invite_used");
  });
});

describe("acceptServerId", () => {
  const hellos = (): Json[] => daemon.received.flatMap((m) => (m.hello ? [m.hello as Json] : []));

  function inviteClient(accept?: (serverId: string) => boolean) {
    const asked: string[] = [];
    let consumed = 0;
    const c = client({
      password: undefined,
      invite: "paseo_inv_ok",
      onInviteConsumed: () => {
        consumed += 1;
      },
      ...(accept
        ? {
            acceptServerId: (serverId: string) => {
              asked.push(serverId);
              return accept(serverId);
            },
          }
        : {}),
    });
    return { c, asked, consumed: () => consumed };
  }

  beforeEach(() => {
    daemon.invites.add("paseo_inv_ok");
  });

  it("leaves the invite unspent and stops when the daemon is turned down", async () => {
    const { c, asked, consumed } = inviteClient(() => false);
    await expect(c.connect()).rejects.toMatchObject({
      name: "DaemonConnectionError",
      code: "DAEMON_IDENTITY_MISMATCH",
    });
    // Several times the longest reconnect delay.
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(asked).toEqual(["host-a"]);
    expect(hellos()).toHaveLength(1);
    expect(daemon.invites.has("paseo_inv_ok")).toBe(true);
    expect(daemon.redeemed.size).toBe(0);
    expect(consumed()).toBe(0);
    expect(c.getConnectionState().status).toBe("disconnected");
  });

  it("redeems on the same socket once the daemon is accepted, and asks once", async () => {
    let answer = true;
    const { c, asked, consumed } = inviteClient(() => answer);
    await c.connect();
    expect(asked).toEqual(["host-a"]);
    expect(hellos().map((h) => h.identify)).toEqual([true, undefined]);
    expect(hellos()[1]).toMatchObject({ invite: "paseo_inv_ok", token: c.inviteToken });
    expect(consumed()).toBe(1);

    // A daemon this client has signed in to is not asked about again.
    answer = false;
    daemon.dropClients();
    await until(() => hellos().length === 3);
    await until(() => c.getConnectionState().status === "connected");
    expect(hellos()[2].identify).toBeUndefined();
    expect(asked).toEqual(["host-a"]);
  });

  it("asks at the welcome of a daemon that cannot identify itself first", async () => {
    daemon.identifies = false;
    const { c, asked, consumed } = inviteClient(() => false);
    await expect(c.connect()).rejects.toMatchObject({ code: "DAEMON_IDENTITY_MISMATCH" });
    await new Promise((resolve) => setTimeout(resolve, 100));
    expect(asked).toEqual(["host-a"]);
    expect(hellos()).toHaveLength(1);
    expect(consumed()).toBe(0);

    // That daemon already redeemed the invite, so the attempt made after the user agrees signs
    // in with the token it was redeemed for.
    const retry = inviteClient(() => true);
    await retry.c.connect();
    expect(retry.c.inviteToken).toBe(c.inviteToken);
    expect(retry.consumed()).toBe(1);
  });

  it("asks at the welcome when there is no invite to spend", async () => {
    const asked: string[] = [];
    const c = client({
      acceptServerId: (serverId) => {
        asked.push(serverId);
        return false;
      },
    });
    await expect(c.connect()).rejects.toMatchObject({ code: "DAEMON_IDENTITY_MISMATCH" });
    expect(asked).toEqual(["host-a"]);
    expect(hellos().map((h) => h.identify)).toEqual([undefined]);
  });

  it("sends one hello without identify when there is no acceptServerId", async () => {
    const { c, consumed } = inviteClient();
    await c.connect();
    expect(hellos()).toHaveLength(1);
    expect("identify" in hellos()[0]).toBe(false);
    expect(consumed()).toBe(1);
  });
});

it("redials at once after an eviction and leaves its close reason unreported", async () => {
  // A backoff this long would outlast the test, so only an immediate redial reconnects.
  const c = client({ reconnect: { baseDelayMs: 60_000, maxDelayMs: 60_000 } });
  await c.connect();
  const states: unknown[] = [];
  c.subscribeConnectionStatus((state) => states.push(state));

  daemon.closeClients(4401, "session evicted");

  await until(() => states.length > 1 && c.getConnectionState().status === "connected");
  expect(states).toContainEqual({ status: "disconnected" });
  expect(JSON.stringify(states)).not.toContain("session evicted");
  expect(c.lastError).toBeNull();
  // Nothing was revoked, so the login still counts.
  expect(c.authFailureReason).toBeNull();
});

it("reports an eviction and stays disconnected when reconnecting is off", async () => {
  const c = client({ reconnect: { enabled: false } });
  await c.connect();
  daemon.closeClients(4401, "session evicted");
  await until(() => c.getConnectionState().status === "disconnected");
  expect(c.getConnectionState()).toMatchObject({ reason: "session evicted" });
  expect(c.lastError).toBe("session evicted");
});

describe("host agent profiles", () => {
  it("lists, saves and applies profiles through the shared client", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities: ["agent_profiles"],
    }));
    daemon.methods.set("provider.list", () => []);
    let stored: unknown[] = [
      { provider: "claude", name: "Existing", options: { thought_level: "low" } },
    ];
    daemon.methods.set("provider.profiles.list", () => stored);
    daemon.methods.set(
      "provider.profiles.replace",
      (params) => (stored = params.profiles as unknown[]),
    );
    daemon.methods.set("agent.create", () => agent("a1"));
    daemon.methods.set("agent.config.apply", () => agent("a1"));
    agents.upsert(agent("a1"), { skipSend: true });

    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage()?.features?.agentProfiles === true);
    const { config } = await c.getDaemonConfig();
    expect(config.agentProfiles).toMatchObject([{ name: "Existing", thinkingOptionId: "low" }]);
    const profile = {
      id: "profile-advisor",
      provider: "claude",
      name: "Advisor",
      notes: "Read-only advice",
      model: "opus",
      modeId: "plan",
      thinkingOptionId: "high",
      systemPrompt: "Analyze the evidence",
      options: { feature: true },
    };
    const saved = await c.patchDaemonConfig({ agentProfiles: [profile] });
    expect(saved.config.agentProfiles).toMatchObject([profile]);
    await expect(
      c.patchDaemonConfig({
        agentProfiles: [{ ...profile, options: { feature: ["unsupported"] } }],
      }),
    ).rejects.toMatchObject({ code: "unsupported" });
    expect(calls("provider.profiles.replace")).toHaveLength(1);
    await c.createAgent({
      workspaceId: "w1",
      provider: profile.provider,
      model: profile.model,
      modeId: profile.modeId,
      thinkingOptionId: profile.thinkingOptionId,
      systemPrompt: profile.systemPrompt,
      providerOptions: profile.options,
    });
    expect(calls("agent.create")[0].params).toMatchObject({
      model: "opus",
      mode: "plan",
      system_prompt: profile.systemPrompt,
      options: { feature: "true", thought_level: "high" },
    });
    await c.applyAgentConfig("a1", { modeId: "plan" }, { expectedProvider: "claude" });
    expect(calls("agent.config.apply")[0].params).toMatchObject({
      id: "a1",
      provider: "claude",
      mode: "plan",
      options: {},
    });
  });
});

describe("provider switching", () => {
  it("switches through agent.provider.switch and reports a queued switch", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities: ["provider_switching"],
    }));
    daemon.methods.set("provider.list", () => []);
    let queued = false;
    daemon.methods.set("agent.provider.switch", (params) => ({
      agent: { ...agent("a1"), provider: queued ? "claude" : params.provider },
      prompt: { queued, op: "op-1" },
    }));

    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage()?.features?.providerSwitching === true);
    const switched = await c.switchAgentProvider("a1", {
      provider: "codex",
      modeId: "auto",
      thinkingOptionId: "high",
      providerOptions: { fast: true },
      text: "carry on",
      images: [{ data: "AAAA", mimeType: "image/png" }],
    });
    expect(calls("agent.provider.switch")[0].params).toMatchObject({
      id: "a1",
      provider: "codex",
      mode: "auto",
      options: { fast: "true", thought_level: "high" },
      prompt: "carry on",
      images: [{ mime: "image/png", base64: "AAAA" }],
    });
    expect(switched.agent?.provider).toBe("codex");
    expect(switched.deliveryStatus).toBeUndefined();

    queued = true;
    const later = await c.switchAgentProvider("a1", { provider: "codex", text: "next" });
    expect(later.deliveryStatus).toBe("queued");
    expect(later.agent?.provider).toBe("claude");
  });
});

describe("slash commands", () => {
  it("lists an agent's commands, and a draft's by provider and directory", async () => {
    daemon.methods.set("agent.commands.list", () => ({
      commands: [
        { name: "compact", description: "Compact", argument_hint: "", kind: "command" },
        { name: "paseo", description: "Paseo reference", argument_hint: "<what>", kind: "skill" },
      ],
    }));
    const c = client();
    await c.connect();
    const listed = await c.listCommands({ agentId: "a1" });
    expect(calls("agent.commands.list")[0].params).toEqual({ id: "a1" });
    expect(listed).toMatchObject({
      agentId: "a1",
      error: null,
      commands: [
        { name: "compact", description: "Compact", argumentHint: "", kind: "command" },
        { name: "paseo", description: "Paseo reference", argumentHint: "<what>", kind: "skill" },
      ],
    });
    await c.listCommands({
      agentId: "__new_agent__",
      draftConfig: { provider: "claude", cwd: "/repo" },
    });
    expect(calls("agent.commands.list")[1].params).toEqual({ provider: "claude", cwd: "/repo" });
  });
});

describe("calls", () => {
  it("interrupts only when the accepted prompt is waiting and reports queued messages", async () => {
    const c = client();
    await c.connect();
    daemon.methods.set("agent.prompt", ({ text }) => ({
      queued: text !== "idle",
      prompt: "prm_1",
      position: text === "idle" ? 0 : 1,
    }));
    daemon.methods.set("agent.queue.promote", () => ({
      cancelled: true,
      steered: false,
      queue: [],
    }));
    await c.sendAgentMessage("a9", "idle", { activeTurnBehavior: "interrupt" });
    expect(await c.sendAgentMessage("a9", "later", { activeTurnBehavior: "queue" })).toEqual({
      deliveryStatus: "queued",
    });
    expect(calls("agent.queue.promote")).toHaveLength(0);
    await c.sendAgentMessage("a9", "now", { activeTurnBehavior: "interrupt" });
    expect(calls("agent.queue.promote").map((call) => call.params)).toEqual([
      { id: "a9", prompt: "prm_1", behavior: "interrupt" },
    ]);
  });

  it("sends attachments to the agent as readable text, not JSON, as TS does", async () => {
    daemon.methods.set("agent.prompt", () => null);
    daemon.methods.set("agent.provider.switch", () => ({ agent: agent("a9") }));
    const c = client();
    await c.connect();
    const attachments: NonNullable<Parameters<typeof c.createAgent>[0]["attachments"]> = [
      {
        type: "text",
        mimeType: "text/plain",
        title: "Earlier",
        text: "chat so far",
        contextKind: "chat_history",
      },
      {
        type: "uploaded_file",
        id: "upload-1",
        fileName: "notes.txt",
        mimeType: "text/plain",
        size: 14,
        path: "/tmp/uploads/upload-1/notes.txt",
      },
      {
        type: "forge_issue",
        mimeType: "application/paseo-forge-issue",
        forge: "github",
        number: 7,
        title: "Broken thing",
        url: "https://github.com/acme/app/issues/7",
      },
      { type: "text", mimeType: "text/plain", title: "Pasted", text: "pasted body" },
    ];
    const expected = [
      "chat so far",
      "Read these",
      "Uploaded file: notes.txt\nPath: /tmp/uploads/upload-1/notes.txt\nMIME: text/plain\nSize: 14 bytes",
      "GitHub Issue #7: Broken thing\nhttps://github.com/acme/app/issues/7",
      "pasted body",
    ].join("\n\n");
    await c.sendAgentMessage("a9", "Read these", { attachments });
    expect(calls("agent.prompt")[0].params).toEqual({ id: "a9", text: expected, images: [] });
    await c.switchAgentProvider("a9", { provider: "claude", text: "Read these", attachments });
    expect(calls("agent.provider.switch")[0].params).toMatchObject({ prompt: expected });
    await c.sendAgentMessage("a9", "", {
      attachments: [{ type: "text", mimeType: "text/plain", title: "Pasted", text: "only this" }],
    });
    expect(calls("agent.prompt")[1].params).toMatchObject({ text: "only this" });
    daemon.methods.set("agent.create", (params) => ({ ...agent("a8"), ...params, id: "a8" }));
    await c.createAgent({
      cwd: "/repo/",
      provider: "claude",
      initialPrompt: "Read these",
      attachments,
    });
    expect(calls("agent.create")[0].params).toMatchObject({ prompt: expected });
  });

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

  it("sends a new chat's attached images with its first prompt", async () => {
    daemon.methods.set("agent.create", (params) => ({ ...agent("a9"), ...params, id: "a9" }));
    const c = client();
    await c.connect();
    await c.createAgent({
      cwd: "/repo/",
      provider: "claude",
      initialPrompt: "what is this?",
      images: [{ data: "aGk=", mimeType: "image/png" }],
    });
    await c.createAgent({ cwd: "/repo/", provider: "claude", initialPrompt: "no photo" });
    expect(calls("agent.create").map((call) => call.params)).toEqual([
      {
        workspace_id: "w1",
        provider: "claude",
        prompt: "what is this?",
        images: [{ mime: "image/png", base64: "aGk=" }],
      },
      { workspace_id: "w1", provider: "claude", prompt: "no photo" },
    ]);
  });

  it.each(["config", "top-level"])(
    "sends a %s tool policy as agent.create's tool_policy",
    async (source) => {
      daemon.methods.set("host.info", () => ({
        id: "host-a",
        name: "laptop",
        version: "0.0.0-test",
        protocol: 1,
        capabilities: ["tool_policy"],
      }));
      daemon.methods.set("agent.create", (params) => ({ ...agent("a9"), ...params, id: "a9" }));
      const c = client();
      await c.connect();
      expect(c.getLastServerInfoMessage()?.features?.toolPolicyEvaluation).toBe(true);
      const toolPolicy = {
        preapproved: [
          { kind: "mcp" as const, server: "paseo", tool: "speak" },
          { kind: "tool" as const, name: "Bash" },
        ],
        unmatched: "deny" as const,
        denyMessage: "Nobody is here.",
      };
      const settings = { provider: "claude", cwd: "/repo/", toolPolicy };
      await c.createAgent(source === "config" ? { config: settings } : settings);
      expect(calls("agent.create")[0].params).toEqual({
        workspace_id: "w1",
        provider: "claude",
        tool_policy: {
          preapproved: toolPolicy.preapproved,
          unmatched: "deny",
          deny_message: "Nobody is here.",
        },
      });
    },
  );

  it.each([
    { preapproved: [], unmatched: "deny" as const },
    { preapproved: [{ kind: "tool" as const, name: "Bash" }] },
  ])("refuses a tool policy an older host cannot evaluate", async (toolPolicy) => {
    const c = client();
    await c.connect();
    await expect(c.createAgent({ provider: "claude", cwd: "/repo/", toolPolicy })).rejects.toThrow(
      "Update the host to use this tool policy.",
    );
    expect(calls("agent.create")).toHaveLength(0);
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

  it("accounts for every public client member, including inherited members", () => {
    expectTypeOf<
      (typeof OLD_CLIENT_METHODS)[number] | (ImplementedClientMethod & keyof OldDaemonClient)
    >().toEqualTypeOf<keyof OldDaemonClient>();
    const c = client();
    for (const name of OLD_CLIENT_METHODS) expect(name in c, name).toBe(true);
    expect(c.helloRejection).toBeNull();
    expect(c.relaySecurityFloor).toBeUndefined();
    expect(c.getFrameCodecs()).toEqual([]);
    expect(c.supportsDrain).toBe(false);
    expect(c.isRelayed).toBe(false);
    expect(c.signedInAnew).toBe(false);
  });

  it("says why once it is closed", async () => {
    const c = client({ closedMessage: "The host was removed" });
    expect(c.getClosedMessage()).toBe("The host was removed");
    expect(() => c.assertOpen()).not.toThrow();
    await c.close();
    expect(() => c.assertOpen()).toThrow("The host was removed");
  });

  it("leaves sync undefined, since the composer checks for it before it queues a message", async () => {
    const c = client();
    expect(c.sync).toBeUndefined();
    await c.close();
  });

  it("reports unsupported requests, synchronous handles and owned observations", async () => {
    const c = client();
    const failure = { code: "unsupported" };
    await expect(c.setAgentModel("agent", null)).rejects.toMatchObject(failure);
    await expect(c.sendHostFrame("route", "data")).rejects.toMatchObject(failure);
    expect(() => c.agentQueue("agent")).toThrow(/not supported by this host/);
    expect(() =>
      c.sendHeartbeat({
        deviceType: "web",
        focusedAgentId: null,
        lastActivityAt: new Date(0).toISOString(),
        appVisible: true,
      }),
    ).toThrow(/not supported by this host/);
    const sub = c.observeMcpServerStatus();
    await expect(sub.ready).rejects.toMatchObject(failure);
    await sub.release();
    const api = createPaseoApi(c);
    await expect(api.agents.list()).rejects.toMatchObject(failure);
    expect(() => api.agents.ref("agent")).toThrow(/not supported/);
    const hosts = api.hosts.observe();
    await expect(hosts.ready).rejects.toMatchObject(failure);
    await hosts.release();

    await api.dispose();
  });
});

describe("external MCP server", () => {
  it("does not send sign-in requests to token-only hosts", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities: ["mcp_server"],
    }));
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.features).toMatchObject({
      mcpServer: true,
      mcpServerOAuth: false,
    });
    await expect(c.createMcpServerApprovalCode([])).rejects.toMatchObject({ code: "unsupported" });
    expect(calls("mcp_server.approval_codes.create")).toHaveLength(0);
  });

  it("maps host capabilities and keeps the settings and sign-in prompt current", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities: ["mcp_server", "mcp_server_oauth"],
    }));
    const status = {
      enabled: true,
      tunnel: null,
      publicUrl: null,
      mcpUrls: [],
      auth: { bearerTokens: true, oauth: true, defaultPermissions: [] },
    };
    let credentials: Json[] = [];
    let approvals: Json[] = [{ id: "pending" }];
    daemon.methods.set("mcp_server.get_status", () => ({ status }));
    daemon.methods.set("mcp_server.access.list", () => ({ credentials, approvals }));
    daemon.methods.set("mcp_server.configure", (patch) => ({
      status: Object.assign(status, patch),
    }));
    daemon.methods.set("mcp_server.tokens.create", (params) => {
      const credential = { id: "token", ...params };
      credentials = [credential];
      return { credential, token: "secret" };
    });
    daemon.methods.set("mcp_server.credentials.revoke", ({ credentialId }) => {
      expect(credentialId).toBe("token");
      credentials = [];
      return { revoked: true };
    });
    daemon.methods.set("mcp_server.approvals.decide", ({ approvalId }) => {
      expect(approvalId).toBe("pending");
      approvals = [];
      return {};
    });
    const code = { code: "12345-67890", expiresAt: "2026-12-01T00:00:00Z" };
    daemon.methods.set("mcp_server.approval_codes.create", () => code);

    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.features).toMatchObject({
      mcpServer: true,
      mcpServerOAuth: true,
    });
    await expect(c.listTunnelProviders("id")).resolves.toEqual({ requestId: "id", providers: [] });
    const server = c.observeMcpServerStatus();
    const access = c.observeMcpServerAccess();
    await expect(server.ready).resolves.toMatchObject({ status });
    await expect(access.ready).resolves.toMatchObject({ credentials, approvals });

    let count = 0;
    let pending = 1;
    access.subscribe({
      snapshot(value) {
        count = value.credentials.length;
        pending = value.approvals?.length ?? 0;
      },
      update() {},
    });
    const publicUrl = "https://example.com/mcp";
    await expect(c.configureMcpServer({ publicUrl })).resolves.toMatchObject({ publicUrl });
    const permissions: DaemonPermission[] = ["daemon.read", "workspace.read"];
    const input = { label: "app", permissions };
    await expect(c.createMcpServerToken(input)).resolves.toEqual({
      credential: { id: "token", ...input },
      token: "secret",
    });
    await until(() => count === 1);
    await expect(c.revokeMcpServerCredential("token")).resolves.toBe(true);
    await until(() => count === 0);
    await c.decideMcpServerApproval({
      approvalId: "pending",
      decision: "approve",
      permissions,
    });
    await until(() => pending === 0);
    await expect(c.createMcpServerApprovalCode(permissions)).resolves.toEqual(code);
    await access.release();
    await server.release();
    const reads = calls("mcp_server.access.list").length;
    await c.createMcpServerToken(input);
    expect(calls("mcp_server.access.list")).toHaveLength(reads);
  });
});

describe("connected clients", () => {
  const session = (sessionId: string, over: Json = {}) => ({
    sessionId,
    principalId: `principal-${sessionId}`,
    name: "Phone",
    clientType: "mobile",
    platform: "ios",
    appVersion: "1.2.3",
    connectedAtMs: 1_700_000_000_000,
    transport: "direct",
    ...over,
  });

  it("advertises device sessions without TS host registration on a cluster-capable client", async () => {
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage() !== null);
    expect(c.getLastServerInfoMessage()!.features).toMatchObject({ connectedClients: true });
    expect(c.getLastServerInfoMessage()!.features?.connectedHosts).toBeUndefined();
  });

  it("marks only the caller's own connection as current and maps the entries", async () => {
    daemon.sessionId = "s-me";
    const snapshot = () => ({
      sessions: [session("s-me"), session("s-other", { clientType: "cli", transport: "local" })],
    });
    daemon.topics.set("daemon.clients", { snapshot });
    daemon.methods.set("daemon.clients.list", snapshot);
    const c = client();
    await c.connect();
    const snapshots: DaemonClientsSnapshot[] = [];
    const sub = c.observeConnectedClients();
    sub.subscribe({ snapshot: (value) => snapshots.push(value), update: () => {} });
    await until(() => snapshots.length === 1);
    expect((await c.listConnectedClients()).sessions).toEqual(snapshots[0].sessions);
    expect(calls("daemon.clients.list")).toHaveLength(1);
    const [me, other] = snapshots[0].sessions;
    expect(me).toMatchObject({
      sessionId: "s-me",
      isCurrentSession: true,
      clientType: "mobile",
      transport: "direct",
      permissions: [],
      socketCount: 1,
      connectedAt: new Date(1_700_000_000_000).toISOString(),
    });
    expect(other).toMatchObject({
      sessionId: "s-other",
      isCurrentSession: false,
      clientType: "cli",
      transport: "local",
    });
    await sub.release();
  });

  it("marks nothing current when the welcome carries no session id", async () => {
    daemon.topics.set("daemon.clients", { snapshot: () => ({ sessions: [session("s-1")] }) });
    const c = client();
    await c.connect();
    const snapshots: DaemonClientsSnapshot[] = [];
    const sub = c.observeConnectedClients();
    sub.subscribe({ snapshot: (value) => snapshots.push(value), update: () => {} });
    await until(() => snapshots.length === 1);
    expect(snapshots[0].sessions[0].isCurrentSession).toBe(false);
    await sub.release();
  });

  it("sends a daemon.clients.changed update with the new list on each change", async () => {
    daemon.topics.set("daemon.clients", { snapshot: () => ({ sessions: [session("s-1")] }) });
    const c = client();
    await c.connect();
    const updates: Json[] = [];
    let snapshots = 0;
    const sub = c.observeConnectedClients();
    sub.subscribe({
      snapshot: () => snapshots++,
      update: (m) => updates.push(m as Json),
    });
    await until(() => snapshots === 1);
    daemon.publish("daemon.clients", {}, { sessions: [session("s-1"), session("s-2")] });
    await until(() => updates.length === 1);
    expect(updates[0]).toMatchObject({
      type: "daemon.clients.changed",
      payload: { subscriptionId: "daemon.clients" },
    });
    expect((updates[0].payload as { sessions: unknown[] }).sessions).toHaveLength(2);
    await sub.release();
  });
});

describe("subscriptions", () => {
  it("relays the agents topic to the app's store and resumes after a drop", async () => {
    agents.upsert(agent("a1"), { skipSend: true });
    const c = client();
    await c.connect();
    const snapshots: { ids: string[]; resumed: boolean }[] = [];
    const deltas: Json[] = [];
    // A resumed snapshot carries no value: the deltas continue from before.
    const ids = (value: unknown) => ((value ?? []) as { id: string }[]).map((a) => a.id);
    const sub = c.rustTopicSource().subscribe(
      "agents",
      {},
      {
        snapshot: (value, info) => snapshots.push({ ids: ids(value), resumed: info.resumed }),
        delta: (value) => deltas.push(value as Json),
        closed: () => {},
      },
    );
    await until(() => snapshots.length === 1);
    expect(snapshots[0]).toEqual({ ids: ["a1"], resumed: false });

    agents.upsert(agent("a2", "running", 20));
    await until(() => deltas.length === 1);
    expect(deltas[0]).toMatchObject({ op: "upsert", item: { id: "a2" } });

    // Drop the socket; publish while the client is away; it resumes with `from`.
    const subsBefore = agentSubs().length;
    daemon.dropClients();
    await until(() => c.getConnectionState().status === "disconnected");
    agents.remove("a1");
    await until(() => deltas.length === 2);
    expect(deltas[1]).toMatchObject({ op: "remove", id: "a1" });
    expect(agentSubs().slice(subsBefore)[0].from).toBe(2);
    sub.close();
  });

  it("takes a fresh snapshot on resync", async () => {
    agents.upsert(agent("a1"), { skipSend: true });
    const c = client();
    await c.connect();
    const snapshots: { ids: string[]; resumed: boolean }[] = [];
    const ids = (value: unknown) => (value as { id: string }[]).map((a) => a.id).sort();
    const sub = c.rustTopicSource().subscribe(
      "agents",
      {},
      {
        snapshot: (value, info) => snapshots.push({ ids: ids(value), resumed: info.resumed }),
        delta: () => {},
        closed: () => {},
      },
    );
    await until(() => snapshots.length === 1);
    agents.items.set("a3", agent("a3"));
    daemon.resync("agents", {});
    // The client re-subscribes without `from`; the fresh snapshot replaces the old one.
    await until(() => snapshots.length === 2);
    expect(agentSubs()[1].from).toBeUndefined();
    expect(snapshots[1]).toEqual({ ids: ["a1", "a3"], resumed: false });
    sub.close();
  });

  /** A topic-source subscription that records what the connection told it. */
  function recorded(c: DaemonClient) {
    const seen: string[] = [];
    const handle = c.rustTopicSource().subscribe(
      "agents",
      {},
      {
        snapshot: (_value, info) => seen.push(info.resumed ? "resumed" : "snapshot"),
        delta: () => seen.push("delta"),
        closed: () => seen.push("closed"),
        interrupted: () => seen.push("interrupted"),
        stalled: () => seen.push("stalled"),
      },
    );
    return { seen, handle };
  }

  it("tells the store each time the connection comes back", async () => {
    const c = client();
    await c.connect();
    let connected = 0;
    const stop = c.rustTopicSource().onConnected?.(() => {
      connected += 1;
    });
    expect(connected).toBe(0);
    daemon.dropClients();
    await until(() => connected === 1);
    expect(c.getConnectionState().status).toBe("connected");
    stop?.();
    daemon.dropClients();
    await until(() => c.getConnectionState().status === "disconnected");
    await until(() => c.getConnectionState().status === "connected");
    expect(connected).toBe(1);
  });

  it("tells the store a dropped socket interrupted a subscription, then resumes it", async () => {
    agents.upsert(agent("a1"), { skipSend: true });
    const c = client();
    await c.connect();
    const { seen, handle } = recorded(c);
    await until(() => seen.length === 1);
    daemon.dropClients();
    await until(() => seen.length === 3);
    expect(seen).toEqual(["snapshot", "interrupted", "resumed"]);
    handle.close();
  });

  it("passes a stalled connection through to the store", async () => {
    const c = client({ password: "wrong" });
    const { seen } = recorded(c);
    await c.connect().catch(() => undefined);
    await until(() => seen.length > 0);
    expect(seen).toEqual(["stalled"]);
  });

  it("stalls instead of closing when the client is disposed, so the store does not reopen", async () => {
    const c = client();
    await c.connect();
    const { seen } = recorded(c);
    await until(() => seen.length === 1);
    await c.close();
    expect(seen).toEqual(["snapshot", "stalled"]);
    const after = recorded(c);
    await until(() => after.seen.length === 1);
    expect(after.seen).toEqual(["stalled"]);
  });

  it("answers permissions and questions once without reading or polling the pending list", async () => {
    daemon.methods.set("agent.permission.decide", (p) => {
      if (p.request_id === "gone") throw new FakeError("not_found", "No pending permission");
      return null;
    });
    const c = client();
    await c.connect();
    await c.respondToPermission("a1", "r1", { behavior: "allow", selectedActionId: "allow-once" });
    await expect(
      c.respondToPermissionAndWait("a1", "r2", { behavior: "deny" }, 2000),
    ).resolves.toMatchObject({ requestId: "r2" });
    await c.respondToPermission("a1", "r3", {
      behavior: "allow",
      updatedInput: { answers: { Path: "Wide", Langs: "Rust, Zig" } },
    });
    await expect(c.respondToPermission("a1", "gone", { behavior: "allow" })).rejects.toThrow(
      /No pending permission/,
    );
    expect(calls("agent.permissions")).toHaveLength(0);
    expect(calls("agent.permission.decide").map((call) => call.params)).toEqual([
      { id: "a1", request_id: "r1", behavior: "allow", selected_action_id: "allow-once" },
      { id: "a1", request_id: "r2", behavior: "deny" },
      {
        id: "a1",
        request_id: "r3",
        behavior: "allow",
        answers: { Path: "Wide", Langs: "Rust, Zig" },
      },
      { id: "a1", request_id: "gone", behavior: "allow" },
    ]);
  });
});

describe("workspace recovery", () => {
  it("leaves recovery off when the host does not advertise it", async () => {
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.features?.workspaceRecovery).toBeUndefined();
  });

  it("uses the host inspection and reopens the workspace without reopening agents", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities: ["workspace_recovery"],
    }));
    let archived = true;
    const missingDirectory = {
      kind: "unavailable",
      reason: "directory_missing",
      message: "The workspace directory is gone: /wt/x",
    };
    daemon.methods.set("workspace.recovery.inspect", (params) => {
      if (params.id === "w2") return missingDirectory;
      return archived
        ? { kind: "unarchive", workspace_name: workspace.title }
        : { kind: "unavailable", reason: "workspace_not_archived", message: "Already active" };
    });
    daemon.methods.set("workspace.unarchive", (params) => {
      if (params.id === "w2") throw new FakeError("conflict", missingDirectory.message);
      archived = false;
      return workspace;
    });
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.features?.workspaceRecovery).toBe(true);
    expect(await c.inspectWorkspaceRecovery("w1")).toEqual({
      kind: "recoverable",
      workspaceId: "w1",
      workspaceName: "repo",
      action: "unarchive",
      branch: null,
    });
    expect(await c.restoreWorkspace("w1")).toBeUndefined();
    expect(calls("workspace.unarchive")[0]?.params).toEqual({ id: "w1" });
    expect(await c.inspectWorkspaceRecovery("w1")).toMatchObject({
      kind: "unavailable",
      reason: "workspace_not_archived",
    });
    expect(await c.inspectWorkspaceRecovery("w2")).toEqual({
      ...missingDirectory,
      workspaceId: "w2",
    });
    await expect(c.restoreWorkspace("w2")).rejects.toMatchObject({
      code: "conflict",
      message: missingDirectory.message,
    });
    expect(calls("agent.unarchive")).toHaveLength(0);
    expect(calls("workspace.create")).toHaveLength(0);
  });
});

describe("permission grants", () => {
  it("leaves grants off when the host does not advertise them", async () => {
    const c = client();
    await c.connect();
    expect(
      (c.getLastServerInfoMessage()?.features as Record<string, unknown>)?.permissionGrants,
    ).toBe(false);
  });

  it("creates, lists and revokes grants with permission.grant.*", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities: ["permission_grants"],
    }));
    const grant = {
      id: "pgr_1",
      agent: "host-a/a1",
      targets: ["host-a/a2", "host-b/a3"],
      created_at: 5,
    };
    let live = [grant];
    // The daemon names agents `<host id>/<agent id>` with host.info's id.
    daemon.methods.set("permission.grant.create", (p) => ({
      ...grant,
      agent: `host-a/${String(p.agent)}`,
    }));
    daemon.methods.set("permission.grant.list", () => live);
    daemon.methods.set("permission.grant.revoke", () => {
      live = [];
      return grant;
    });
    const c = client();
    await c.connect();
    expect(
      (c.getLastServerInfoMessage()?.features as Record<string, unknown>)?.permissionGrants,
    ).toBe(true);
    // The app keys hosts by server_info's serverId and builds agent refs from it, so it must be
    // the daemon's host id for refs to match the grants' agents and targets.
    const serverId = c.getLastServerInfoMessage()?.serverId;
    expect(serverId).toBe("host-a");
    expect(await c.createPermissionGrant("a1", [`${serverId}/a2`, "host-b/a3"])).toEqual({
      ...grant,
      agent: `${serverId}/a1`,
    });
    expect(calls("permission.grant.create")[0]?.params).toEqual({
      agent: "a1",
      targets: ["host-a/a2", "host-b/a3"],
    });
    expect(await c.listPermissionGrants("a1")).toEqual([grant]);
    expect(calls("permission.grant.list")[0]?.params).toEqual({ agent: "a1" });
    expect(await c.revokePermissionGrant("pgr_1")).toEqual(grant);
    expect(calls("permission.grant.revoke")[0]?.params).toEqual({ id: "pgr_1" });
    expect(await c.listPermissionGrants()).toEqual([]);
    expect(calls("permission.grant.list")[1]?.params).toEqual({});
  });
});

describe("archived workspaces", () => {
  function advertise(capabilities: string[]) {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities,
    }));
  }

  it("leaves the archive list off when the host does not advertise it", async () => {
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.features?.workspaceArchiveList).toBeUndefined();
  });

  it("exports archive descriptors without enabling sync or replaying the first page", async () => {
    advertise(["workspace_archive_list"]);
    const c = client();
    await c.connect();
    expect(ARCHIVE_HEAD_LIMIT).toBe(100);
    expect(ArchivedAgentHead.key({ workspaceId: "w2" })).toBe("w2");
    expect(ArchivedWorkspaceHead.key({})).toBe("head");
    expect(c.getLastServerInfoMessage()?.features?.archiveHeads).toBeUndefined();
    await expect(
      c.listArchivedWorkspaces({
        limit: 1,
        before: { archivedAt: "2026-12-09T12:00:00.000Z", workspaceId: "w2" },
      }),
    ).rejects.toMatchObject({ code: "unsupported" });
    expect(calls("workspace.archive.list")).toHaveLength(0);
  });

  it("maps the archive boundary only on hosts advertising live heads", async () => {
    advertise(["workspace_archive_list", "archive_heads"]);
    daemon.methods.set("workspace.archive.list", () => ({ workspaces: [], has_more: false }));
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.features).toMatchObject({
      archiveHeads: true,
      archivedAgentsFilter: true,
    });
    await c.listArchivedWorkspaces({
      limit: 2,
      query: "login",
      before: { archivedAt: "2026-12-09T12:00:00.001Z", workspaceId: "w2" },
    });
    expect(calls("workspace.archive.list")[0].params).toEqual({
      limit: 2,
      query: "login",
      before: { archived_at: Date.UTC(2026, 11, 9, 12, 0, 0, 1), workspace_id: "w2" },
    });
  });

  it("pages archived roots by time and id, searching only titles within the workspace", async () => {
    advertise(["workspace_archive_list", "archive_heads"]);
    const archived = { ...agent("a"), archived: true, archived_at: 10, title: "Fix terminal" };
    let rows = [
      { ...archived, id: "b", updated_at: 99 },
      archived,
      { ...archived, id: "child", parent: "a", updated_at: 30 },
      { ...archived, id: "old", archived_at: 1, updated_at: 100, title: "Other" },
    ];
    daemon.methods.set("agent.list", () => rows);
    const c = client();
    await c.connect();
    const filter = { workspaceId: "w1", archivedOnly: true, excludeSubagents: true };
    const byArchive = await c.fetchAgentHistory({
      filter,
      sort: [{ key: "archived_at", direction: "desc" }],
    });
    expect(byArchive.entries.map((entry) => entry.agent.id)).toEqual(["a", "b", "old"]);
    const first = await c.fetchAgentHistory({ filter, search: "trmnl", page: { limit: 1 } });
    expect(calls("agent.list")[0].params).toEqual({ workspace_id: "w1", archived: true });
    expect(first.entries).toMatchObject([
      { agent: { id: "a", archivedAt: new Date(10).toISOString() } },
    ]);
    expect(first.pageInfo.hasMore).toBe(true);
    const cursor = first.pageInfo.nextCursor;
    if (!cursor) throw new Error("Missing cursor");
    rows = rows.filter((row) => row.id !== "a");
    const rest = await c.fetchAgentHistory({ filter, search: "trmnl", page: { limit: 1, cursor } });
    expect(rest.entries).toMatchObject([{ agent: { id: "b" } }]);
    expect(rest.pageInfo).toEqual({ prevCursor: cursor, nextCursor: null, hasMore: false });
    expect((await c.fetchAgentHistory({ filter, search: "repo" })).entries).toEqual([]);
    await expect(
      c.fetchAgentHistory({ filter, page: { limit: 1, cursor: "bad" } }),
    ).rejects.toMatchObject({ code: "invalid_cursor" });
  });

  it("cancels an in-flight archive search on the same host", async () => {
    advertise(["workspace_archive_list"]);
    daemon.methods.set("workspace.archive.list", () => new Promise(() => {}));
    const c = client();
    await c.connect();
    const controller = new AbortController();
    const pending = c.listArchivedWorkspaces({
      limit: 25,
      query: "fix",
      signal: controller.signal,
    });
    await until(() => calls("workspace.archive.list").length === 1);
    const request = calls("workspace.archive.list")[0];
    expect(request.params).toEqual({ limit: 25, query: "fix" });
    const reason = new Error("search superseded");
    controller.abort(reason);
    await expect(pending).rejects.toBe(reason);
    await until(() => wasCancelled(request));
  });

  it("maps workspace.archive.list rows to the app's archived workspaces", async () => {
    advertise(["workspace_archive_list"]);
    const archivedAt = Date.UTC(2026, 11, 9, 12, 0, 0);
    daemon.methods.set("workspace.archive.list", () => ({
      workspaces: [
        {
          workspace_id: "w2",
          project_id: "p1",
          project_name: "repo",
          name: "fix-login",
          bookmark: "fix-login",
          archived_at: archivedAt,
          agents: [{ id: "a1", title: null, provider: "claude" }],
        },
        {
          workspace_id: "w3",
          project_id: "p1",
          project_name: "repo",
          name: "scratch",
          bookmark: null,
          archived_at: archivedAt - 1,
          agents: [],
        },
      ],
      has_more: true,
    }));
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.features?.workspaceArchiveList).toBe(true);
    const listed = await c.listArchivedWorkspaces({ limit: 2, query: "fix", workspaceId: "w2" });
    expect(calls("workspace.archive.list")[0]?.params).toEqual({
      limit: 2,
      query: "fix",
      workspace_id: "w2",
    });
    expect(listed).toEqual({
      workspaces: [
        {
          workspaceId: "w2",
          projectId: "p1",
          projectName: "repo",
          name: "fix-login",
          branch: "fix-login",
          archivedAt: "2026-12-09T12:00:00.000Z",
          agents: [{ id: "a1", title: null, provider: "claude" }],
        },
        {
          workspaceId: "w3",
          projectId: "p1",
          projectName: "repo",
          name: "scratch",
          branch: null,
          archivedAt: "2026-12-09T11:59:59.999Z",
          agents: [],
        },
      ],
      hasMore: true,
    });
  });

  it("maps archive warnings, blocked results and forced retries", async () => {
    advertise(["workspace_archive_warnings"]);
    const warnings = [{ message: "Preview is live", plugin: { id: "preview", name: "Preview" } }];
    const row = { workspace_id: "w1", warnings };
    daemon.methods.set("workspace.archive.inspect", () => ({ results: [{ ...row, error: null }] }));
    daemon.methods.set("workspace.archive", (params) => {
      if (!params.force) throw new FakeError("conflict", "Preview: Preview is live", { warnings });
      return { ...workspace, archived: true, archived_at: 10 };
    });
    daemon.methods.set("project.remove", (params) => {
      if (!params.force) throw new FakeError("conflict", "Blocked", { blocked: [row] });
      return { ok: true };
    });
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.features?.workspaceArchiveWarnings).toBe(true);
    await expect(c.inspectWorkspaceArchive(["w1"])).resolves.toMatchObject({
      results: [{ workspaceId: "w1", warnings, error: null }],
      error: null,
    });
    expect(calls("workspace.archive.inspect")[0].params).toEqual({ workspace_ids: ["w1"] });
    await expect(c.archiveWorkspace("w1")).resolves.toMatchObject({
      archivedAt: null,
      warnings,
      error: "Preview: Preview is live",
    });
    expect(calls("workspace.archive")[0].params).toEqual({ id: "w1", force: false });
    await expect(c.archiveWorkspace("w1", undefined, { force: true })).resolves.toMatchObject({
      error: null,
    });
    await expect(c.removeProject("p1")).rejects.toMatchObject({
      name: "ProjectRemoveBlockedError",
      blocked: [{ workspaceId: "w1", warnings }],
      removedWorkspaceIds: [],
    });
    await expect(c.removeProject("p1", { force: true })).resolves.toMatchObject({
      removedWorkspaceIds: ["w1"],
    });
  });

  it("dates an archive by the daemon's archived_at", async () => {
    const archivedAt = Date.UTC(2026, 11, 9, 8, 30, 0);
    daemon.methods.set("workspace.archive", () => ({
      ...workspace,
      archived: true,
      archived_at: archivedAt,
    }));
    const c = client();
    await c.connect();
    expect((await c.archiveWorkspace("w1")).archivedAt).toBe("2026-12-09T08:30:00.000Z");
    expect(calls("agent.list")).toHaveLength(0);
  });

  it("restores and undoes with workspace.unarchive alone", async () => {
    daemon.methods.set("workspace.archive", () => ({ ...workspace, archived: true }));
    daemon.methods.set("workspace.unarchive", () => workspace);
    const c = client();
    await c.connect();
    await c.archiveWorkspace("w1");
    await c.undoWorkspaceArchive("w1");
    await c.restoreWorkspace("w1");
    expect(calls("workspace.unarchive").map((m) => m.params)).toEqual([{ id: "w1" }, { id: "w1" }]);
    expect(calls("agent.unarchive")).toHaveLength(0);
  });
});

describe("worktree setup", () => {
  const wt: Workspace = { ...workspace, id: "w2", kind: "added", path: "/wt/x", bookmark: "x" };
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

  it("turns on the setup features", async () => {
    const c = client();
    await c.connect();
    const features = c.getLastServerInfoMessage()?.features;
    expect(features).toMatchObject({ workspaceSetupObservation: true, workspaceSetupRun: true });
  });

  it("advertises the sort times the app's automatic workspace sorts need", async () => {
    const c = client();
    await c.connect();
    const features = c.getLastServerInfoMessage()?.features;
    expect(features).toMatchObject({ workspaceSortTimes: true });
  });

  it("reports refused setup runs as errors", async () => {
    let started = false;
    daemon.methods.set("workspace.setup.run", (p) => {
      expect(p).toEqual({ workspace_id: "w2" });
      if (started) throw new FakeError("conflict", "setup is already running");
      started = true;
      return run("running");
    });
    const c = client();
    await c.connect();
    expect(await c.runWorkspaceSetup("w2", "r2")).toEqual({
      requestId: "r2",
      workspaceId: "w2",
      started: true,
      error: null,
    });
    expect(await c.runWorkspaceSetup("w2", "r3")).toMatchObject({
      started: false,
      error: "setup is already running",
    });
  });
});

describe("terminals and uploads", () => {
  it("streams terminal.output with byte-offset seqs and resumes from them", async () => {
    daemon.topics.set("terminal.output", {
      binary: true,
      snapshot: (params) => {
        if (params.id !== "t1") throw new FakeError("not_found", "no terminal");
        return { cols: 80, rows: 24, replay: "$ " };
      },
    });
    const c = client();
    await c.connect();
    const snapshots: { value: unknown; resumed: boolean; seq?: number }[] = [];
    const output: string[] = [];
    const closed: Error[] = [];
    const sub = c.rustTopicSource().subscribe(
      "terminal.output",
      { id: "t1" },
      {
        snapshot: (value, info) => snapshots.push({ value, ...info }),
        delta: () => {},
        binary: (payload) => output.push(new TextDecoder().decode(payload)),
        closed: (error) => closed.push(error),
      },
    );
    await until(() => snapshots.length === 1);
    expect(snapshots[0]).toEqual({
      value: { cols: 80, rows: 24, replay: "$ " },
      resumed: false,
      seq: 0,
    });
    daemon.sendBinary("terminal.output", { id: "t1" }, new TextEncoder().encode("ls\r\n"));
    await until(() => output.length === 1);
    expect(output).toEqual(["ls\r\n"]);

    // A reconnect resumes from the bytes received: the ones sent while away follow, no replay.
    const outputSubs = () => daemon.received.filter((m) => m.sub === "terminal.output");
    const subsBefore = outputSubs().length;
    daemon.dropClients();
    await until(() => c.getConnectionState().status === "disconnected");
    daemon.sendBinary("terminal.output", { id: "t1" }, new TextEncoder().encode("missed\r\n"));
    await until(() => output.length === 2);
    expect(outputSubs().slice(subsBefore)[0].from).toBe(4);
    expect(snapshots[1]).toEqual({ value: undefined, resumed: true, seq: 4 });
    expect(output[1]).toBe("missed\r\n");

    // A subscriber that fell behind gets resync: a fresh subscription replays the screen again.
    daemon.resync("terminal.output", { id: "t1" });
    await until(() => snapshots.length === 3);
    expect(snapshots[2]).toMatchObject({ resumed: false, seq: 12 });

    daemon.close("terminal.output", { id: "t1" }, "not_found", "terminal exited");
    await until(() => closed.length === 1);
    expect(closed[0]).toMatchObject({ code: "not_found" });
    sub.close();
  });

  it("resumes terminal.output from a caller's offset, or replays when the bytes are gone", async () => {
    daemon.topics.set("terminal.output", {
      binary: true,
      snapshot: () => ({ cols: 80, rows: 24, replay: "$ " }),
    });
    const c = client();
    await c.connect();
    for (const chunk of ["ls\r\n", "pwd\r\n"]) {
      daemon.sendBinary("terminal.output", { id: "t1" }, new TextEncoder().encode(chunk));
    }
    const open = (from: number) => {
      const seen: { resumed: boolean; seq?: number; output: string[] } = {
        resumed: false,
        output: [],
      };
      let ready = false;
      const handle = c.rustTopicSource().subscribe(
        "terminal.output",
        { id: "t1" },
        {
          snapshot: (_value, info) => {
            Object.assign(seen, info);
            ready = true;
          },
          delta: () => {},
          binary: (payload) => seen.output.push(new TextDecoder().decode(payload)),
          closed: () => {},
        },
        { from },
      );
      return { seen, handle, ready: () => ready };
    };

    const resumed = open(4);
    await until(() => resumed.ready() && resumed.seen.output.length === 1);
    expect(resumed.seen).toEqual({ resumed: true, seq: 4, output: ["pwd\r\n"] });
    expect(daemon.received.findLast((m) => m.sub === "terminal.output")?.from).toBe(4);
    resumed.handle.close();

    daemon.truncateLog("terminal.output", { id: "t1" });
    const fresh = open(4);
    await until(() => fresh.ready());
    expect(fresh.seen).toEqual({ resumed: false, seq: 9, output: [] });
    fresh.handle.close();
  });

  it("maps voice mode onto voice.start: events, audio upload, playback acks and stop", async () => {
    daemon.capabilities = ["dictation", "speech"];
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities: ["dictation", "speech"],
    }));
    daemon.methods.set("speech.readiness", () => ({
      realtimeVoice: { enabled: true, available: true, reasonCode: "ready", message: "ok" },
    }));
    let finish: (() => void) | null = null;
    daemon.methods.set("voice.start", (_p, _msg, emit) => {
      emit("started", { session: "vce_1", channel: 9, agentId: "agt_1" });
      emit("voice_input_state", { isSpeaking: true });
      emit("audio_output", {
        id: "aud_1:0",
        groupId: "aud_1",
        chunkIndex: 0,
        isLastChunk: true,
        audio: "AAA=",
        format: "pcm",
        isVoiceMode: true,
      });
      return new Promise((resolve) => {
        finish = () => resolve({ ok: true });
      });
    });
    daemon.methods.set("voice.played", () => ({ ok: true }));
    daemon.methods.set("voice.stop", () => {
      finish?.();
      return { ok: true };
    });
    const c = client();
    const seen: string[] = [];
    c.on("voice_input_state", (m) => seen.push(`speaking:${String(m.payload.isSpeaking)}`));
    c.on("audio_output", (m) => seen.push(`audio:${m.payload.id}`));
    await c.connect();
    await until(() => c.getLastServerInfoMessage()?.features?.speechSettings === true);
    expect(c.getLastServerInfoMessage()?.capabilities?.voice?.voice).toEqual({
      enabled: true,
      reason: "",
    });

    const r = await c.setVoiceMode(true, "agt_1");
    expect(r).toMatchObject({ enabled: true, agentId: "agt_1", accepted: true, error: null });
    expect(calls("voice.start")[0].params).toEqual({ agent: "agt_1" });
    await until(() => seen.length === 2);
    expect(seen).toEqual(["speaking:true", "audio:aud_1:0"]);

    await c.sendVoiceAudioChunk(Buffer.from("pcm1").toString("base64"), "audio/pcm", false);
    await c.sendVoiceAudioChunk(Buffer.from("pcm2").toString("base64"), "audio/pcm", false);
    await until(() => daemon.uploads.length === 2);
    expect(daemon.uploads.map((u) => [u.channel, Buffer.from(u.payload).toString()])).toEqual([
      [9, "pcm1"],
      [9, "pcm2"],
    ]);

    await c.audioPlayed("aud_1:0");
    expect(calls("voice.played")[0].params).toEqual({ session: "vce_1", id: "aud_1:0" });

    await expect(c.setVoiceMode(false)).resolves.toMatchObject({ enabled: false, accepted: true });
    expect(calls("voice.stop")[0].params).toEqual({ session: "vce_1" });
  });

  it("refuses voice mode with the host's reason and reason code", async () => {
    daemon.capabilities = ["speech"];
    daemon.methods.set("voice.start", () => {
      throw new FakeError(
        "failed_precondition",
        "Voice mode is off. Turn it on in Settings > Voice.",
        {
          reasonCode: "disabled",
        },
      );
    });
    const c = client();
    await c.connect();
    await expect(c.setVoiceMode(true, "agt_1")).rejects.toThrow(
      "Voice mode is off. Turn it on in Settings > Voice. (disabled)",
    );
  });

  it("reports voice unsupported without the speech capability", async () => {
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage() !== null);
    const info = c.getLastServerInfoMessage()!;
    expect(info.capabilities?.voice?.voice).toEqual({
      enabled: false,
      reason: "Voice mode is not supported by this host",
    });
    expect(info.features?.speechSettings).toBeUndefined();
    expect((info.features as Record<string, unknown>)?.groqTextToSpeech).toBeUndefined();
    expect((info.features as Record<string, unknown>)?.groqSpeechToText).toBeUndefined();
  });

  it("offers Groq speaking and listening only when the host lists speech.groq", async () => {
    daemon.capabilities = ["speech", "speech.groq"];
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities: ["speech", "speech.groq"],
    }));
    daemon.methods.set("speech.readiness", () => ({
      realtimeVoice: { enabled: false, available: false, reasonCode: "disabled", message: "off" },
    }));
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage()?.features?.speechSettings === true);
    const features = c.getLastServerInfoMessage()!.features as Record<string, unknown>;
    expect(features.groqTextToSpeech).toBe(true);
    expect(features.groqSpeechToText).toBe(true);
  });

  it("maps idle cleanup controls and preserves omitted settings on partial writes", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities: ["idle_runtime_cleanup"],
    }));
    daemon.methods.set("provider.list", () => []);
    const settings = { enabled: true, force: false, hook: "notify-idle" };
    daemon.methods.set("agent.idle_cleanup.get", () => settings);
    daemon.methods.set("agent.idle_cleanup.patch", (patch) => Object.assign(settings, patch));
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.features).toMatchObject({
      idleRuntimeCleanupSetting: true,
      forceIdleRuntimeCleanup: true,
      idleRuntimeCleanupHook: true,
    });
    expect((await c.getDaemonConfig()).config).toMatchObject({
      idleRuntimeCleanup: true,
      forceIdleRuntimeCleanup: false,
      idleRuntimeCleanupHook: "notify-idle",
    });
    await c.patchDaemonConfig({ forceIdleRuntimeCleanup: true });
    await c.patchDaemonConfig({ idleRuntimeCleanupHook: "" });
    const saved = await c.patchDaemonConfig({ idleRuntimeCleanup: false });
    expect(calls("agent.idle_cleanup.patch").map((call) => call.params)).toEqual([
      { force: true },
      { hook: "" },
      { enabled: false },
    ]);
    expect(saved.config).toMatchObject({
      idleRuntimeCleanup: false,
      forceIdleRuntimeCleanup: true,
      idleRuntimeCleanupHook: "",
    });
  });

  it("hides idle cleanup and avoids its RPCs on older hosts", async () => {
    daemon.methods.set("provider.list", () => []);
    const c = client();
    await c.connect();
    const features = c.getLastServerInfoMessage()?.features;
    expect(features?.idleRuntimeCleanupSetting).toBeUndefined();
    expect(features?.forceIdleRuntimeCleanup).toBeUndefined();
    expect(features?.idleRuntimeCleanupHook).toBeUndefined();
    expect((await c.getDaemonConfig()).config.idleRuntimeCleanup).toBeUndefined();
    await expect(c.patchDaemonConfig({ idleRuntimeCleanup: true })).rejects.toThrow(
      "Changing these host settings",
    );
    expect(calls("agent.idle_cleanup.get")).toEqual([]);
    expect(calls("agent.idle_cleanup.patch")).toEqual([]);
  });

  it("reads and patches speech settings through the daemon config", async () => {
    daemon.capabilities = ["speech"];
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities: ["speech"],
    }));
    daemon.methods.set("speech.readiness", () => ({
      realtimeVoice: { enabled: false, available: false, reasonCode: "disabled", message: "off" },
    }));
    daemon.methods.set("provider.list", () => []);
    const features = {
      dictation: { enabled: true, stt: { provider: "openai", hasApiKey: false } },
      voiceMode: {
        enabled: false,
        stt: { provider: "openai", hasApiKey: false },
        tts: { provider: "openai", hasApiKey: false },
      },
    };
    daemon.methods.set("speech.settings.get", () => ({ features, envOverrides: {} }));
    daemon.methods.set("speech.settings.patch", () => ({ features, envOverrides: {} }));
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage() !== null);
    const read = await c.getDaemonConfig();
    expect(read.config.features).toEqual(features);
    expect(read.config.envOverrides).toEqual({});
    await c.patchDaemonConfig({ features: { voiceMode: { enabled: true } } });
    expect(calls("speech.settings.patch")[0].params).toEqual({
      patch: { voiceMode: { enabled: true } },
    });
    expect(c.getLastServerInfoMessage()?.capabilities?.voice?.voice).toEqual({
      enabled: false,
      reason: "off",
    });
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
    expect(calls("dictation.start")[0].params).toEqual({ mime: "audio/webm", preview: true });
    expect(calls("dictation.preview")).toHaveLength(0);
  });

  it("delivers a negotiated dictation preview before final transcription", async () => {
    daemon.methods.set("dictation.start", () => ({ session: "d1", channel: 7, preview: true }));
    daemon.methods.set("dictation.preview", () => ({ text: "hello" }));
    daemon.methods.set("dictation.finish", () => ({ text: "hello world" }));
    const c = client();
    await c.connect();
    const previews: unknown[] = [];
    c.on("dictation_stream_partial", (message) => previews.push(message.payload));

    await c.startDictationStream("x", "audio/pcm;rate=16000;bits=16");
    await until(() => previews.length === 1, 4_000);
    expect(previews).toEqual([{ dictationId: "x", text: "hello", previewOnly: true }]);
    expect(calls("dictation.preview")[0].params).toEqual({ session: "d1" });
    expect(calls("dictation.finish")).toHaveLength(0);
    await expect(c.finishDictationStream("x", 0)).resolves.toEqual({
      dictationId: "x",
      text: "hello world",
    });
  });

  // The app waits for an ack per chunk before it finishes the clip.
  it("acks each dictation chunk once it is uploaded", async () => {
    daemon.methods.set("dictation.start", () => ({ session: "d1", channel: 7 }));
    const c = client();
    await c.connect();
    const acks: unknown[] = [];
    c.on("dictation_stream_ack", (m) => acks.push(m.payload));
    await c.startDictationStream("x", "audio/webm");
    c.sendDictationStreamChunk("x", 0, Buffer.from("abc").toString("base64"), "audio/webm");
    c.sendDictationStreamChunk("x", 1, Buffer.from("def").toString("base64"), "audio/webm");
    await until(() => acks.length === 2);
    expect(acks).toEqual([
      { dictationId: "x", ackSeq: 0 },
      { dictationId: "x", ackSeq: 1 },
    ]);
  });
});

describe("dictation errors", () => {
  it("rejects a chunk the connection could not send, so the app replays the clip", async () => {
    daemon.methods.set("dictation.start", () => ({ session: "d1", channel: 7 }));
    const c = client();
    await c.connect();
    await c.startDictationStream("x", "audio/webm");
    await c.close();
    const error = await c.sendDictationStreamChunk("x", 0, "YWJj", "audio/webm").catch((e) => e);
    expect(error).toBeInstanceOf(DictationStreamError);
    expect(error.retryable).toBe(true);
  });

  it("says whether sending the same clip again can help", async () => {
    const c = client();
    await c.connect();
    daemon.methods.set("dictation.start", () => {
      throw new FakeError("failed_precondition", "Dictation is off");
    });
    const off = await c.startDictationStream("x", "audio/webm").catch((e) => e);
    expect(off).toBeInstanceOf(DictationStreamError);
    expect([off.message, off.retryable]).toEqual(["Dictation is off", false]);

    daemon.methods.set("dictation.start", () => ({ session: "d1", channel: 7 }));
    daemon.methods.set("dictation.finish", () => {
      throw new FakeError("unavailable", "transcription failed");
    });
    await c.startDictationStream("y", "audio/webm");
    const failed = await c.finishDictationStream("y", 0).catch((e) => e);
    expect([failed.message, failed.retryable]).toEqual(["transcription failed", true]);
  });

  it("times out a start within the app's limit", async () => {
    daemon.methods.set("dictation.start", () => new Promise(() => {}));
    const c = client();
    await c.connect();
    const error = await c
      .startDictationStream("x", "audio/webm", { timeoutMs: 50 })
      .catch((e) => e);
    expect(error).toBeInstanceOf(DictationStreamError);
    expect(error.retryable).toBe(true);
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
    const c = client({ frameCodecs: ["deflate"] });
    await c.connect();
    expect(daemon.negotiated).toEqual(["deflate"]);
    await until(() => c.getLastServerInfoMessage() !== null);
    expect(c.getLastServerInfoMessage()!.hostname).toBe("laptop");

    // Snapshots and deltas ride channel 0.
    agents.upsert(agent("a1"), { skipSend: true });
    let first: unknown = null;
    const updates: Json[] = [];
    const agentSub = c.rustTopicSource().subscribe(
      "agents",
      {},
      {
        snapshot: (value) => (first = value),
        delta: (value) => updates.push(value as Json),
        closed: () => {},
      },
    );
    await until(() => first !== null);
    expect((first as { id: string }[]).map((a) => a.id)).toEqual(["a1"]);
    for (const id of ["a2", "a3"]) agents.upsert(agent(id, "running", 20));
    await until(() => updates.length === 2);
    expect(updates[1]).toMatchObject({ op: "upsert", item: { id: "a3" } });
    agentSub.close();

    // Terminal output: repeated chunks back-reference earlier frames on the channel.
    const seen: string[] = [];
    let snapshots = 0;
    const sub = c.rustTopicSource().subscribe(
      "terminal.output",
      { id: "t1" },
      {
        snapshot: () => (snapshots += 1),
        delta: () => {},
        binary: (payload) => seen.push(new TextDecoder().decode(payload)),
        closed: () => {},
      },
    );
    await until(() => snapshots === 1);
    const line = "   Compiling paseo-core v0.1.0 (/home/user/rust/crates/core)\r\n";
    const big = "x".repeat(200_000);
    for (const chunk of [line, line, big, line]) {
      daemon.sendBinary("terminal.output", { id: "t1" }, new TextEncoder().encode(chunk));
    }
    await until(() => seen.length === 4);
    expect(seen).toEqual([line, line, big, line]);

    // A resync opens a new subscription whose channel gets a fresh stream.
    daemon.resync("terminal.output", { id: "t1" });
    await until(() => snapshots === 2);
    daemon.sendBinary("terminal.output", { id: "t1" }, new TextEncoder().encode("after\r\n"));
    await until(() => seen.length === 5);
    expect(seen[4]).toBe("after\r\n");
    sub.close();
    expect(c.getConnectionState().status).toBe("connected");
  });

  it("drops the socket on an undecodable frame and reconnects with fresh decoders", async () => {
    const c = client({ frameCodecs: ["deflate"] });
    await c.connect();
    const hellos = () => daemon.received.filter((m) => m.hello).length;
    // Flags compressed, channel 0, and a payload with an invalid deflate block type.
    daemon.sendRaw(new Uint8Array([1, 0, 0, 0xff, 0xff, 0xff, 0xff]));
    await until(() => hellos() === 2 && c.getConnectionState().status === "connected");
    expect(daemon.negotiated).toEqual(["deflate", "deflate"]);
    expect(await c.measureLatency({ timeoutMs: 2000 })).toBeGreaterThanOrEqual(0);
  });
});

describe("cluster", () => {
  it("keeps a member's dictation on the origin host, where its upload channel lives", async () => {
    daemon.methods.set("host.list", () => [
      { id: "host-a", name: "laptop", reachable: true },
      { id: "host-b", name: "desktop", reachable: true },
    ]);
    daemon.methods.set("dictation.start", () => ({ session: "d1", channel: 7 }));
    daemon.methods.set("dictation.finish", () => ({ text: "hi" }));
    const origin = client();
    await origin.connect();
    await origin.listHosts();
    const routed = client({
      transportFactory: createHostChannelTransport(origin, "host-b", "test", null),
    });
    await routed.connect();
    await routed.startDictationStream("x", "audio/webm");
    expect(await routed.finishDictationStream("x", 0)).toEqual({ dictationId: "x", text: "hi" });
    expect(calls("dictation.start")[0].host).toBeUndefined();
    expect(calls("dictation.finish")[0].host).toBeUndefined();
    await routed.close();
  });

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
    let ready = false;
    const sub = routed
      .rustTopicSource()
      .subscribe(
        "agents",
        {},
        { snapshot: () => (ready = true), delta: () => {}, closed: () => {} },
      );
    await until(() => ready);
    expect(agentSubs().at(-1)?.host).toBe("host-b");
    // Closing the subscription and the member client leaves the origin connected.
    const wireId = agentSubs().at(-1)?.id;
    expect(typeof wireId).toBe("number");
    sub.close();
    await routed.close();
    const unsubscribed = (m: Json) => m.unsub === wireId;
    await until(() => daemon.received.some(unsubscribed));
    expect(origin.isConnected).toBe(true);
  });
});

describe("cluster member reachability", () => {
  it("preserves routed reachability when the hosts subscription resumes without a snapshot", async () => {
    const hosts = new Map<string, Json>([
      ["host-a", { id: "host-a", name: "laptop", reachable: true }],
      ["host-b", { id: "host-b", name: "desktop", reachable: true }],
    ]);
    daemon.topics.set("hosts", { snapshot: () => [...hosts.values()] });
    const origin = client();
    await origin.connect();
    const routed = client({
      transportFactory: createHostChannelTransport(origin, "host-b", "test", null),
    });
    await routed.connect();
    expect(routed.isConnected).toBe(true);

    const helloCount = () => daemon.received.filter((message) => message.hello).length;
    daemon.dropClients();
    await until(
      () =>
        helloCount() >= 2 &&
        origin.getConnectionState().status === "connected" &&
        daemon.subscribers("hosts") === 1,
    );

    // The fake daemon replies to a valid `from` with an ack that has no snapshot value.
    // The route cache must retain its last hosts snapshot until deltas arrive.
    expect(routed.isConnected).toBe(true);
    expect(routed.lastError).toBeNull();
    await routed.close();
    await origin.close();
  });

  it("re-reads a routed member's host.info when its daemon is upgraded", async () => {
    let info = { version: "0.1.0", revision: "aaaaaaaaa", capabilities: [] as string[] };
    daemon.methods.set("host.info", () => ({ id: "host-b", name: "box", protocol: 1, ...info }));
    const hosts = new Map<string, Json>([
      ["host-a", { id: "host-a", name: "laptop", reachable: true }],
      ["host-b", { id: "host-b", name: "box", reachable: true, ...info }],
    ]);
    daemon.topics.set("hosts", { snapshot: () => [...hosts.values()] });
    const origin = client();
    await origin.connect();
    const routed = client({
      transportFactory: createHostChannelTransport(origin, "host-b", "test", null),
    });
    await routed.connect();
    expect(routed.getLastServerInfoMessage()!.versionLabel).toBe("0.1.0-aaaaaaaaa");

    // The member restarts on a new build; the origin's socket never drops, so no welcome.
    info = { version: "0.1.0", revision: "bbbbbbbbb", capabilities: ["provider_cli_inspect"] };
    const upgraded = { id: "host-b", name: "box", reachable: true, ...info };
    hosts.set("host-b", upgraded);
    daemon.publish("hosts", {}, { op: "upsert", item: upgraded });
    await until(() => routed.getLastServerInfoMessage()!.versionLabel === "0.1.0-bbbbbbbbb");
    expect(routed.getLastServerInfoMessage()!.features?.providerInstallation).toBe(true);
    await routed.close();
    await origin.close();
  });

  it("reports a routed member disconnected while the origin cannot reach it", async () => {
    const hosts = new Map<string, Json>([
      ["host-a", { id: "host-a", name: "laptop", reachable: true }],
      ["host-b", { id: "host-b", name: "desktop", reachable: true }],
    ]);
    daemon.topics.set("hosts", { snapshot: () => [...hosts.values()] });
    const origin = client();
    await origin.connect();
    const routed = client({
      transportFactory: createHostChannelTransport(origin, "host-b", "test", null),
    });
    const seen: string[] = [];
    routed.subscribeConnectionStatus((s) => seen.push(s.status));
    await routed.connect();
    expect(routed.isConnected).toBe(true);

    const down = { id: "host-b", name: "desktop", reachable: false };
    hosts.set("host-b", down);
    daemon.publish("hosts", {}, { op: "upsert", item: down });
    await until(() => routed.getConnectionState().status === "disconnected");
    expect(seen.at(-1)).toBe("disconnected");
    expect(routed.lastError).toContain("host-b");
    expect(origin.isConnected).toBe(true);
    await expect(routed.measureLatency()).rejects.toThrow("not reachable");

    // A fresh routed client (a probe) refuses to connect while the member is down.
    const probe = client({
      transportFactory: createHostChannelTransport(origin, "host-b", "probe", null),
    });
    await expect(probe.connect()).rejects.toThrow("not reachable");
    await probe.close();

    hosts.set("host-b", { ...down, reachable: true });
    daemon.publish("hosts", {}, { op: "upsert", item: hosts.get("host-b") });
    await until(() => routed.isConnected);
    expect(seen.at(-1)).toBe("connected");
    await routed.close();
  });

  it("tells a routed topic source it reconnected when the member is reachable again", async () => {
    const hosts = new Map<string, Json>([
      ["host-a", { id: "host-a", name: "laptop", reachable: true }],
      ["host-b", { id: "host-b", name: "desktop", reachable: true }],
    ]);
    daemon.topics.set("hosts", { snapshot: () => [...hosts.values()] });
    const origin = client();
    await origin.connect();
    const routed = client({
      transportFactory: createHostChannelTransport(origin, "host-b", "test", null),
    });
    await routed.connect();
    let reconnects = 0;
    const stop = routed.rustTopicSource().onConnected!(() => (reconnects += 1));

    // The link to the member drops while the origin's socket stays up: no reconnect yet.
    const down = { id: "host-b", name: "desktop", reachable: false };
    hosts.set("host-b", down);
    daemon.publish("hosts", {}, { op: "upsert", item: down });
    await until(() => routed.getConnectionState().status === "disconnected");
    expect(reconnects).toBe(0);
    expect(origin.isConnected).toBe(true);

    // The link comes back: the store reopens what failed meanwhile, at once.
    hosts.set("host-b", { ...down, reachable: true });
    daemon.publish("hosts", {}, { op: "upsert", item: hosts.get("host-b") });
    await until(() => reconnects === 1);
    // Another host's change leaves it alone.
    const other = { id: "host-a", name: "laptop", reachable: true, version: "x" };
    daemon.publish("hosts", {}, { op: "upsert", item: other });
    await new Promise((resolve) => setTimeout(resolve, 50));
    expect(reconnects).toBe(1);

    stop();
    hosts.set("host-b", down);
    daemon.publish("hosts", {}, { op: "upsert", item: down });
    await until(() => routed.getConnectionState().status === "disconnected");
    hosts.set("host-b", { ...down, reachable: true });
    daemon.publish("hosts", {}, { op: "upsert", item: hosts.get("host-b") });
    await until(() => routed.isConnected);
    expect(reconnects).toBe(1);
    await routed.close();
    await origin.close();
  });
});

describe("connection liveness", () => {
  it("reports a timed-out call with DAEMON_REQUEST_TIMEOUT", async () => {
    const c = client();
    await c.connect();
    daemon.methods.set("host.info", () => new Promise(() => {}));
    const err = await c.measureLatency({ timeoutMs: 50 }).catch((e) => e);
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
  it("rejects MCP preference changes when the host does not advertise the capability", async () => {
    daemon.methods.set("host.info", () => ({
      id: "old-host",
      name: "old host",
      version: "test",
      protocol: 1,
      capabilities: ["provider_settings"],
    }));
    const c = client();
    await c.connect();
    await expect(c.patchDaemonConfig({ mcp: { injectIntoAgents: false } })).rejects.toMatchObject({
      code: "unsupported",
    });
    expect(calls("daemon.mcp_injection.set")).toHaveLength(0);
  });

  it("surfaces stale-host errors when saving the MCP preference", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "test",
      protocol: 1,
      capabilities: ["mcp_injection_preference"],
    }));
    daemon.methods.set("daemon.mcp_injection.set", () => {
      throw new FakeError("not_found", "method unavailable on this host version");
    });
    const c = client();
    await c.connect();
    await expect(c.patchDaemonConfig({ mcp: { injectIntoAgents: false } })).rejects.toMatchObject({
      code: "not_found",
      message: "method unavailable on this host version",
    });
  });

  it("rejects unsupported settings before applying a supported provider edit", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "test",
      protocol: 1,
      capabilities: ["provider_settings", "mcp_injection_preference"],
    }));
    daemon.methods.set("provider.list", () => []);
    let injectionEnabled = true;
    daemon.methods.set("daemon.mcp_injection.get", () => ({ enabled: injectionEnabled }));
    daemon.methods.set("daemon.mcp_injection.set", (params) => {
      injectionEnabled = Boolean(params.enabled);
      return { enabled: injectionEnabled };
    });
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage()?.features?.providersSnapshot === true);
    const providers = { claude: { enabled: false } };
    await expect(
      c.patchDaemonConfig({ providers, mcp: { enabled: false, injectIntoAgents: false } }),
    ).rejects.toMatchObject({
      code: "unsupported",
    });
    await expect(c.patchDaemonConfig({ providers, agentProfiles: [] })).rejects.toMatchObject({
      code: "unsupported",
    });
    expect(calls("provider.settings.set_enabled")).toHaveLength(0);
    await expect(c.patchDaemonConfig({ mcp: { injectIntoAgents: false } })).resolves.toMatchObject({
      config: { mcp: { injectIntoAgents: false } },
    });
    expect(calls("daemon.mcp_injection.set")[0].params).toEqual({ enabled: false });
    await expect(c.patchDaemonConfig({ mcp: { injectIntoAgents: true } })).resolves.toMatchObject({
      config: { mcp: { injectIntoAgents: true } },
    });
  });

  it("keeps the provider guard on single control edits", async () => {
    agents.upsert(agent("a1"));
    daemon.methods.set("agent.config.apply", () => agent("a1"));
    const c = client();
    await c.connect();
    const guard = { expectedProvider: "codex" };
    await expect(c.setAgentModel("a1", "other", guard)).rejects.toMatchObject({ code: "conflict" });
    await expect(c.setAgentMode("a1", "plan", guard)).rejects.toMatchObject({ code: "conflict" });
    await expect(c.setAgentThinkingOption("a1", "high", guard)).rejects.toMatchObject({
      code: "conflict",
    });
    await expect(c.setAgentOptions("a1", { effort: "high" }, guard)).rejects.toMatchObject({
      code: "conflict",
    });
    expect(calls("agent.config.apply")).toHaveLength(0);
    await c.setAgentMode("a1", "plan", { expectedProvider: "claude" });
    expect(calls("agent.config.apply")[0]?.params).toMatchObject({
      id: "a1",
      provider: "claude",
      mode: "plan",
    });
  });

  it("resolves draft controls for the selected model and launches with explicit edits", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "test",
      protocol: 1,
      capabilities: ["provider_controls"],
    }));
    daemon.methods.set("provider.list", () => [
      { id: "fake", name: "Fake", available: true, models: [{ id: "m2", name: "Two" }], modes: [] },
    ]);
    daemon.methods.set("provider.controls.list", (p) => {
      if (p.model !== "m2") throw new FakeError("unavailable", "probe unavailable");
      return [
        {
          id: "speed",
          name: "Speed",
          current: "normal",
          choices: [
            { id: "normal", name: "Normal" },
            { id: "fast", name: "Fast" },
          ],
        },
      ];
    });
    daemon.methods.set("agent.create", () => agent("a1"));
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage()?.features?.providersSnapshot === true);
    const draft = {
      provider: "fake",
      model: "m2",
      cwd: "/repo",
      modeId: "plan",
      thinkingOptionId: "high",
    };
    const [first, edited] = await Promise.all([
      c.listProviderControls(draft),
      c.listProviderControls(
        { ...draft, featureValues: { speed: "normal" }, providerOptions: { speed: "fast" } },
        { requestId: "c1" },
      ),
    ]);
    expect(first).toMatchObject({
      options: { speed: "normal" },
      controls: [
        { type: "select", key: "speed", choices: [{ value: "normal" }, { value: "fast" }] },
      ],
    });
    expect(edited).toMatchObject({
      provider: "fake",
      requestId: "c1",
      error: null,
      options: { speed: "fast" },
    });
    expect(calls("provider.controls.list").map((m) => m.params)).toEqual([
      { provider: "fake", mode: "plan", model: "m2", thought_level: "high" },
    ]);
    await c.createAgent({ ...draft, workspaceId: "w1", providerOptions: edited.options });
    expect(calls("agent.create")[0]?.params).toMatchObject({
      provider: "fake",
      mode: "plan",
      model: "m2",
      options: { speed: "fast", thought_level: "high" },
    });
    await expect(
      c.createAgent({
        ...draft,
        workspaceId: "w1",
        providerOptions: { speed: { unsupported: true } },
      }),
    ).rejects.toMatchObject({ code: "unsupported" });
    expect(calls("agent.create")).toHaveLength(1);
    const api = createPaseoApi(c);
    await expect(
      api.providers.listControls({ provider: "fake/m3", cwd: "/repo" }),
    ).resolves.toMatchObject({ error: "probe unavailable" });
    await expect(c.listProviderControls({ ...draft, model: "m3" })).resolves.toMatchObject({
      error: "probe unavailable",
    });
    await api.dispose();
  });

  it("reports unsupported draft controls inline on an older destination", async () => {
    const c = client();
    await c.connect();
    const result = await c.listProviderControls({ provider: "fake", cwd: "/repo" });
    expect(result.error).toMatch(/not supported/);
    expect(result.options).toBeUndefined();
    expect(calls("provider.controls.list")).toEqual([]);
  });

  it("reads the host's current diagnostic even with a populated provider cache", async () => {
    const c = client();
    await c.connect();
    const provider = { id: "codex", name: "Codex", available: true, models: [], modes: [] };
    daemon.methods.set("provider.list", () => [provider]);
    await c.getProvidersSnapshot();
    daemon.methods.set("provider.list", () => [
      { ...provider, available: false, diagnostic: "CLI not found" },
    ]);
    await expect(c.getProviderDiagnostic("codex", { requestId: "check" })).resolves.toEqual({
      provider: "codex",
      requestId: "check",
      diagnostic: "Codex\n  Diagnostic: CLI not found\n  Models: —\n  Status: Unavailable",
    });
    const api = createPaseoApi(c);
    await expect(api.providers.diagnostic("claude")).resolves.toMatchObject({
      diagnostic: "claude\n  Error: Provider claude is not configured",
    });
    await api.dispose();
    daemon.methods.set("provider.list", () => {
      throw new FakeError("unavailable", "provider failed");
    });
    await expect(c.getProviderDiagnostic("codex")).rejects.toMatchObject({ code: "unavailable" });
  });

  it("maps provider.list onto the snapshot, models and modes", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities: ["provider_settings"],
    }));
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
    expect(calls("provider.list")).toHaveLength(1);
    daemon.methods.set("provider.catalog.refresh", () => [
      {
        id: "claude",
        name: "Claude",
        available: true,
        models: [{ id: "new-opus", name: "New Opus" }],
        modes: [],
      },
    ]);
    await c.refreshProvidersSnapshot({ providers: ["claude"] });
    expect(calls("provider.catalog.refresh")[0]?.params).toEqual({ providers: ["claude"] });
    expect((await c.listProviderModels("claude")).models[0]?.id).toBe("new-opus");

    daemon.methods.set("provider.settings.set_enabled", () => [
      { id: "claude", name: "Claude", available: true, enabled: false, models: [], modes: [] },
    ]);
    const { config } = await c.patchDaemonConfig({ providers: { claude: { enabled: false } } });
    expect(calls("provider.settings.set_enabled")[0]?.params).toEqual({
      providers: { claude: false },
    });
    expect(config.providers?.claude?.enabled).toBe(false);
    expect((await c.getProvidersSnapshot()).entries[0]?.enabled).toBe(false);
    expect(calls("provider.list")).toHaveLength(1);
  });

  it("adds, edits, signs in and removes accounts of a provider", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities: ["provider_settings", "provider_instances"],
    }));
    const provider = (id: string, name: string, more = {}) => ({
      id,
      name,
      available: true,
      models: [],
      modes: [],
      ...more,
    });
    let work: Record<string, unknown> | null = null;
    const settings = {
      fields: [
        { type: "directory", key: "configDir", label: "Folder" },
        {
          type: "secret",
          key: "apiKey",
          label: "API key",
          required: true,
          visible_when: { key: "credentialSource", equals: "api_key" },
        },
      ],
      managed_dir_path: "/home/me/.paseo-rs/providers/claude-work",
      values: { configDir: { mode: "managed" } },
      secret_status: { apiKey: false },
    };
    const account = (id: string, name: string, more = {}) => ({
      id,
      name,
      can_duplicate: true,
      removable: false,
      env: [],
      ...more,
    });
    const accounts = () => ({
      providers: [
        account("claude", "Claude"),
        account("mine", "Mine", { extends: "claude" }),
        account("custom", "Custom", {
          can_duplicate: false,
          command: ["/opt/acp", "--acp"],
          env: ["TOKEN"],
        }),
        ...(work ? [account("claude-work", "Work", { ...work, extends: "claude" })] : []),
      ],
    });
    daemon.methods.set("provider.list", () => [
      provider("claude", "Claude"),
      provider("mine", "Mine", { extends: "claude" }),
      provider("custom", "Custom"),
      ...(work
        ? [provider("claude-work", "Work", { extends: "claude", config_error: "needs an API key" })]
        : []),
    ]);
    daemon.methods.set("provider.instances.list", accounts);
    daemon.methods.set("provider.instances.patch", (params) => {
      const { remove } = params as { remove: string[] };
      work =
        remove.length > 0 ? null : { removable: true, settings, sign_in_command: "claude /login" };
      return accounts();
    });
    daemon.methods.set("provider.instances.secrets.set", () => ({
      provider: "claude-work",
      secret_status: { apiKey: true },
    }));
    daemon.methods.set("provider.catalog.refresh", () => {
      throw new FakeError("unavailable", "refreshing claude-work: not signed in");
    });
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage()?.features?.providerInstances === true);
    expect(c.getLastServerInfoMessage()?.features?.providerRemoval).toBe(true);

    const created = await c.patchDaemonConfig({
      providers: { "claude-work": { extends: "claude", label: "Work" } },
    });
    expect(calls("provider.instances.patch")[0]?.params).toEqual({
      providers: { "claude-work": { extends: "claude", name: "Work" } },
      remove: [],
    });
    expect(created.config.providers?.["claude-work"]).toMatchObject({
      enabled: true,
      extends: "claude",
      instanceSettings: { configDir: { mode: "managed" } },
    });
    // The app offers Remove for what has `extends` here; the host cannot remove these two.
    expect(created.config.providers?.mine?.extends).toBeUndefined();
    expect(created.config.providers?.custom).toEqual({
      enabled: true,
      label: "Custom",
      command: ["/opt/acp", "--acp"],
      env: { TOKEN: "" },
    });

    // A new account has no models until it is signed in; that does not fail its creation.
    await c.refreshProvidersSnapshot({ providers: ["claude-work"] });
    await expect(c.refreshProvidersSnapshot({ providers: ["claude"] })).rejects.toThrow();
    const entries = new Map((await c.getProvidersSnapshot()).entries.map((e) => [e.provider, e]));
    expect(entries.get("claude-work")).toMatchObject({
      status: "error",
      error: "needs an API key",
      source: "custom",
      extends: "claude",
      signInCommand: "claude /login",
      instanceSettings: {
        managedDirPath: "/home/me/.paseo-rs/providers/claude-work",
        secretStatus: { apiKey: false },
      },
    });
    expect(entries.get("claude-work")?.instanceSettings?.fields[1]).toEqual({
      type: "secret",
      key: "apiKey",
      label: "API key",
      required: true,
      visibleWhen: { key: "credentialSource", equals: "api_key" },
    });
    expect(entries.get("mine")?.source).toBeUndefined();
    // Not duplicable, as TS marks a custom agent command.
    expect(entries.get("custom")?.extends).toBe("acp");
    expect(entries.get("claude")?.status).toBe("ready");

    const instanceSettings = { credentialSource: "api_key" };
    await c.patchDaemonConfig({ providers: { "claude-work": { instanceSettings } } });
    expect(calls("provider.instances.patch")[1]?.params).toEqual({
      providers: { "claude-work": { instance_settings: instanceSettings } },
      remove: [],
    });
    expect(await c.setProviderInstanceSecrets("claude-work", { apiKey: "sk" })).toMatchObject({
      provider: "claude-work",
      secretStatus: { apiKey: true },
      error: null,
    });
    expect(calls("provider.instances.secrets.set")[0]?.params).toEqual({
      provider: "claude-work",
      secrets: { apiKey: "sk" },
    });
    await expect(
      c.patchDaemonConfig({ providers: { x: { extends: "acp", label: "X", command: ["x"] } } }),
    ).rejects.toThrow();

    const removed = await c.patchDaemonConfig({ removeProviders: ["claude-work"] });
    expect(calls("provider.instances.patch")[2]?.params).toEqual({
      providers: {},
      remove: ["claude-work"],
    });
    expect(removed.config.providers?.["claude-work"]).toBeUndefined();
  });

  it("passes a plugin-declared default mode on as defaultModeId", async () => {
    daemon.methods.set("provider.list", () => [
      {
        id: "antigravity",
        name: "Antigravity",
        available: true,
        models: [],
        modes: [
          { id: "default", name: "Default" },
          {
            id: "full-access",
            name: "Full access",
            is_default: true,
            icon: "ShieldOff",
            color_tier: "dangerous",
          },
        ],
        default_mode: "full-access",
      },
      // Daemons before default_mode, and providers without a declared default.
      {
        id: "claude",
        name: "Claude",
        available: true,
        models: [],
        modes: [{ id: "default", name: "Default", is_default: true }],
      },
    ]);
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage()?.features?.providersSnapshot === true);
    const snap = await c.getProvidersSnapshot();
    expect(snap.entries.map((e) => [e.provider, e.defaultModeId])).toEqual([
      ["antigravity", "full-access"],
      ["claude", undefined],
    ]);
  });
});

describe("files", () => {
  it("reads current image bytes when a conditional read has no RS revision", async () => {
    daemon.methods.set("file.read", () => ({ binary: true, base64: "AQID", size: 3, mtime: 1000 }));
    const c = client();
    await c.connect();
    const result = await c.readFileConditional("/repo", "image.png", {
      ifRevision: "old",
      maxBytes: 2,
    });
    expect(calls("file.read")[0].params).toEqual({
      cwd: "/repo",
      path: "image.png",
      if_revision: "old",
    });
    expect(result).toEqual({
      status: "modified",
      path: "image.png",
      bytes: new Uint8Array([1, 2]),
      size: 3,
      kind: "image",
      mime: "image/png",
      modifiedAt: "1970-01-01T00:00:01.000Z",
    });
  });

  it("stages an attachment outside the workspace and returns its host path", async () => {
    const path = "/home/me/.paseo-rs/uploads/u1/shot.png";
    daemon.methods.set("file.upload", () => ({ upload: "u1", channel: 9 }));
    daemon.methods.set("file.upload.finish", () => ({ path, size: 3 }));
    const c = client();
    await c.connect();
    const bytes = new Uint8Array([1, 2, 3]);
    const result = await c.uploadFile({
      requestId: "r1",
      fileName: "shot.png",
      mimeType: "image/png",
      bytes,
    });
    expect(calls("file.upload")[0].params).toEqual({ path: "shot.png", size: 3 });
    expect(daemon.uploads[0]).toMatchObject({ channel: 9, payload: bytes });
    expect(daemon.uploads.at(-1)).toMatchObject({ channel: 9, flags: FRAME_END });
    expect(calls("file.upload.finish")[0].params).toEqual({ upload: "u1" });
    expect(result).toEqual({
      requestId: "r1",
      error: null,
      file: {
        type: "uploaded_file",
        id: "u1",
        fileName: "shot.png",
        mimeType: "image/png",
        size: 3,
        path,
      },
    });
  });

  it("returns an upload error without a file when staging fails", async () => {
    daemon.methods.set("file.upload", () => ({ upload: "u1", channel: 9 }));
    daemon.methods.set("file.upload.finish", () => {
      throw new FakeError("internal", "disk full");
    });
    const c = client();
    await c.connect();
    expect(
      await c.uploadFile({ fileName: "a.txt", mimeType: "text/plain", bytes: new ArrayBuffer(0) }),
    ).toEqual({
      requestId: expect.any(String),
      file: null,
      error: expect.stringContaining("disk full"),
    });
  });

  it("sends rustFileUpload bytes on the upload channel, ending with END", async () => {
    daemon.methods.set("file.upload", () => ({ upload: "u1", channel: 9 }));
    daemon.methods.set("file.upload.finish", () => ({ path: "big.txt", size: 0 }));
    const c = client();
    await c.connect();
    const bytes = new Uint8Array(600 * 1024).fill(120);
    await c.rustFileUpload(
      { workspace_id: "w1", path: "big.txt", overwrite: true, if_mtime: 0 },
      bytes,
    );
    expect(calls("file.upload")[0].params).toEqual({
      workspace_id: "w1",
      path: "big.txt",
      overwrite: true,
      if_mtime: 0,
      size: bytes.length,
    });
    expect(calls("file.upload.finish")[0].params).toEqual({ upload: "u1" });
    const sent = daemon.uploads.filter((u) => u.channel === 9);
    expect(sent.reduce((n, u) => n + u.payload.length, 0)).toBe(bytes.length);
    expect(sent.at(-1)).toMatchObject({ flags: FRAME_END, payload: new Uint8Array(0) });
    expect(sent.slice(0, -1).every((u) => u.flags === 0)).toBe(true);
  });
});

describe("scripts", () => {
  it("starts a script; script status and topic-backed observers are the app's", async () => {
    daemon.methods.set("script.start", () => ({
      id: "t1",
      workspace_id: "w1",
      title: "dev",
      cols: 80,
      rows: 24,
      running: true,
      script: "dev",
      created_at: 1,
    }));
    const c = client();
    await c.connect();
    expect(await c.startWorkspaceScript("w1", "dev")).toMatchObject({
      terminalId: "t1",
      error: null,
    });
    expect(calls("script.start")[0].params).toEqual({ workspace_id: "w1", name: "dev" });
    // packages/app/src/runtime/directory-sync/script-status-source.rust.ts reads `script.list`
    // and the `terminals` topic; runtime/host-discovery.rust.ts holds `hosts`.
    const old = c as unknown as Record<string, (...a: unknown[]) => unknown>;
    for (const name of ["listWorkspaceScripts", "startWorkspaceScriptWithStatus"])
      await expect(old[name]("w1", "dev")).rejects.toThrow(/not supported/);
    await expect((old.observeHosts() as { ready: Promise<unknown> }).ready).rejects.toThrow(
      /not supported/,
    );
    expect(old.observeUntrustedProjects).toBeUndefined();
    expect(daemon.received.filter((m) => m.sub === "terminals")).toEqual([]);
  });
});

describe("project actions", () => {
  it("uses host names, restores attention and maps recent project suggestions", async () => {
    daemon.methods.set("project.rename", (p) => ({
      ...project,
      custom_name: p.custom_name ? "Mine" : undefined,
    }));
    daemon.methods.set("workspace.mark_unread", () => ({ target: "a1" }));
    daemon.methods.set("project.suggestions", () => ({
      suggestions: [
        {
          root_path: "/work",
          display_name: "work",
          session_count: 2,
          provider_ids: ["codex"],
          last_activity_at: 1000,
        },
      ],
      provider_errors: [{ provider: "claude", message: "unreadable" }],
    }));
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.features).toMatchObject({
      workspaceMarkUnread: true,
      projectSuggestions: true,
    });
    expect(await c.renameProject("p1", " Mine ")).toEqual({ customName: "Mine" });
    expect(await c.renameProject("p1", null)).toEqual({ customName: null });
    expect(calls("project.rename").map((m) => m.params)).toEqual([
      { id: "p1", custom_name: " Mine " },
      { id: "p1", custom_name: null },
    ]);
    await c.markWorkspaceUnread("w1");
    expect(calls("workspace.mark_unread")[0]?.params).toEqual({ workspace_id: "w1" });
    const since = new Date(1000).toISOString();
    expect(
      await c.listProjectSuggestions({
        requestId: "req",
        providers: ["codex", "claude"],
        since,
        limit: 1,
      }),
    ).toEqual({
      requestId: "req",
      suggestions: [
        {
          rootPath: "/work",
          displayName: "work",
          sessionCount: 2,
          providerIds: ["codex"],
          lastActivityAt: since,
        },
      ],
      providerErrors: [{ provider: "claude", message: "unreadable" }],
    });
    expect(calls("project.suggestions")[0]?.params).toEqual({
      providers: ["codex", "claude"],
      since: 1000,
      limit: 1,
    });
    await expect(c.listProjectSuggestions({ since: "invalid" })).rejects.toThrow("Invalid since");
  });

  it("requires the corresponding host capabilities before sending", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "old",
      version: "0.1.0",
      protocol: 1,
      capabilities: [],
    }));
    const c = client();
    await c.connect();
    await expect(c.renameProject("p1", null)).rejects.toThrow("Update the host");
    await expect(c.markWorkspaceUnread("w1")).rejects.toThrow("Update the host");
    await expect(c.listProjectSuggestions()).rejects.toThrow("Update the host");
    expect(calls("project.rename")).toEqual([]);
    expect(calls("workspace.mark_unread")).toEqual([]);
    expect(calls("project.suggestions")).toEqual([]);
  });
});

describe("agent actions", () => {
  it("marks each selection read in one call without enumerating attention", async () => {
    daemon.methods.set("attention.mark_read", () => ({ cleared: 1 }));
    const c = client();
    await c.connect();
    await c.clearAgentAttention("a1");
    await c.clearAgentAttention(["a2", "a3"]);
    await c.clearWorkspaceAttention(["w1", "w2"]);
    expect(calls("attention.mark_read").map((m) => m.params)).toEqual([
      { agent_ids: ["a1"] },
      { agent_ids: ["a2", "a3"] },
      { workspace_ids: ["w1", "w2"] },
    ]);
    expect(calls("attention.clear")).toEqual([]);
    expect(calls("attention.list")).toEqual([]);
  });

  it("uses one native operation per config request and returns stale revisions unchanged", async () => {
    const revision = { mtimeMs: 1000, size: 10 };
    const repoRoot = "/repo";
    const config = { worktree: { setup: ["npm ci"] } };
    const read = { requestId: "read", repoRoot, ok: true, config, revision };
    const stale = {
      requestId: "write",
      repoRoot,
      ok: false,
      error: { code: "stale_project_config", currentRevision: revision },
    };
    daemon.methods.set("project.config.read", () => read);
    daemon.methods.set("project.config.write", () => stale);
    const c = client();
    await c.connect();
    const input = { requestId: "write", repoRoot, config, expectedRevision: null };
    expect(await c.readProjectConfig(repoRoot, "read")).toEqual(read);
    expect(await c.writeProjectConfig(input)).toEqual(stale);
    expect(calls("project.config.read").map((m) => m.params)).toEqual([
      { requestId: "read", repoRoot },
    ]);
    expect(calls("project.config.write").map((m) => m.params)).toEqual([input]);
    for (const name of ["file.read", "file.write", "workspace.list"])
      expect(calls(name)).toEqual([]);
  });

  it("creates a terminal and clones a project directly on the destination host", async () => {
    daemon.methods.set("terminal.session.create", (p) => ({
      terminal: {
        id: "term-1",
        name: p.name,
        title: p.name,
        cwd: p.cwd,
        workspaceId: "w1",
        createdAt: "2026-12-18T00:00:00Z",
        isScript: false,
        activity: null,
      },
      createdTerminal: {
        id: "term-1",
        title: p.name,
        workspace_id: "w1",
        created_at: 1,
        running: true,
        rows: 24,
        cols: 80,
      },
      requestId: p.requestId,
      error: null,
    }));
    daemon.methods.set("terminal.session.rename", (p) => ({
      requestId: p.requestId,
      success: true,
      error: null,
    }));
    daemon.methods.set("terminal.session.close", (p) => ({ ...p, success: true }));
    const input = { repo: "org/repo", targetDirectory: "/projects", cloneProtocol: "ssh" as const };
    const clonedProject = {
      projectId: "p",
      projectKey: "root:abc",
      projectDisplayName: "repo",
      projectRootPath: "/projects/repo",
      projectKind: "git",
    };
    daemon.methods.set("project.clone.github", () => ({
      requestId: "clone-1",
      repo: input.repo,
      checkoutPath: clonedProject.projectRootPath,
      project: clonedProject,
      error: null,
    }));
    const c = client();
    await c.connect();
    const created = await c.createTerminal("/repo/sub", "build");
    expect(created.requestId).toBeTruthy();
    expect(created.terminal?.workspaceId).toBe("w1");
    expect(created.createdTerminal?.id).toBe(created.terminal?.id);
    const rename = { terminalId: "term-1", title: "  logs  ", requestId: "rename" };
    expect(await c.renameTerminal(rename)).toEqual({
      requestId: "rename",
      success: true,
      error: null,
    });
    expect(await c.killTerminal("term-1", "close")).toEqual({
      terminalId: "term-1",
      success: true,
      requestId: "close",
    });
    expect((await c.cloneGithubProject(input, "clone-1")).project).toEqual(clonedProject);
    expect(calls("terminal.session.create").map((m) => m.params)).toEqual([
      { cwd: "/repo/sub", name: "build", requestId: created.requestId },
    ]);
    expect(calls("terminal.session.rename").map((m) => m.params)).toEqual([rename]);
    expect(calls("terminal.session.close").map((m) => m.params)).toEqual([
      { terminalId: "term-1", requestId: "close" },
    ]);
    expect(calls("project.clone.github").map((m) => m.params)).toEqual([
      { ...input, requestId: "clone-1" },
    ]);
    for (const name of [
      "workspace.list",
      "workspace.get",
      "project.clone",
      "project.list",
      "terminal.list",
      "system.home",
      "terminal.create",
      "terminal.rename",
      "terminal.remove",
    ])
      expect(calls(name)).toEqual([]);
  });

  it.each([true, false])(
    "gates clone and terminal requests on the destination (modern entry: %s)",
    async (modernEntry) => {
      const capabilities = [
        "project_clone_github",
        "terminal_session_commands",
        "terminal_create_cwd",
      ];
      daemon.methods.set("host.info", (_, msg) => ({
        id: msg.host ?? "host-a",
        name: "peer",
        version: "1",
        protocol: 1,
        capabilities: (msg.host === "host-b") !== modernEntry ? capabilities : [],
      }));
      daemon.topics.set("hosts", { snapshot: () => [{ id: "host-b", reachable: true }] });
      const origin = client();
      await origin.connect();
      const routed = client({
        transportFactory: createHostChannelTransport(origin, "host-b", "test", null),
      });
      await routed.connect();
      const [modern, old] = modernEntry ? [origin, routed] : [routed, origin];
      expect(modern.getLastServerInfoMessage()?.features?.projectGithubClone).toBe(true);
      expect(old.getLastServerInfoMessage()?.features?.projectGithubClone).toBe(false);
      const input = {
        repo: "org/repo",
        targetDirectory: "/projects",
        cloneProtocol: "https" as const,
      };
      const defaultColors = { foreground: "#ffffff", background: "#000000" };
      expect((await old.cloneGithubProject(input)).error).toMatch(/Update the host/);
      expect((await old.createTerminal("/repo")).error).toMatch(/Update the host/);
      expect((await old.renameTerminal({ terminalId: "t", title: "hello" })).error).toMatch(
        /Update the host/,
      );
      await expect(old.killTerminal("t")).rejects.toThrow("Update the host");
      expect(
        (await modern.createTerminal("/repo", "build", "color", { defaultColors })).error,
      ).toMatch(/Update the host/);
      daemon.methods.set("project.clone.github", (p) => ({
        requestId: p.requestId,
        repo: p.repo,
        checkoutPath: "/projects/repo",
        project: null,
        error: "occupied",
      }));
      daemon.methods.set("terminal.session.create", (p) => ({
        requestId: p.requestId,
        terminal: null,
        error: "spawn",
      }));
      const clone = await modern.cloneGithubProject(input);
      expect(clone.error).toBe("occupied");
      expect(clone.requestId).toBeTruthy();
      expect(await modern.createTerminal("/repo", undefined, "new")).toEqual({
        requestId: "new",
        terminal: null,
        error: "spawn",
      });
      const target = modernEntry ? undefined : "host-b";
      expect(calls("project.clone.github").map((m) => [m.host, m.params])).toEqual([
        [target, { ...input, requestId: clone.requestId }],
      ]);
      expect(calls("terminal.session.create").map((m) => [m.host, m.params])).toEqual([
        [target, { cwd: "/repo", requestId: "new" }],
      ]);
      for (const method of [
        "terminal.session.rename",
        "terminal.session.close",
        "terminal.create",
        "terminal.remove",
        "workspace.list",
        "project.list",
        "project.clone",
      ])
        expect(calls(method)).toEqual([]);
    },
  );

  it("keeps terminal claims per client across reconnect and enqueues input without waiting", async () => {
    const colors = { foreground: "#ffffff", background: "#121212" };
    daemon.methods.set("terminal.session.create", (p) => ({
      terminal: null,
      error: "refused",
      requestId: p.requestId,
    }));
    daemon.methods.set("terminal.palette", () => ({ ok: true }));
    daemon.methods.set("terminal.resize", () => ({}));
    let release!: () => void;
    const blocked = new Promise<void>((resolve) => {
      release = resolve;
    });
    daemon.methods.set("terminal.input", () => blocked);
    const a = client();
    const b = client();
    await Promise.all([a.connect(), b.connect()]);
    await a.createTerminal("/repo", "test", "launch", { defaultColors: colors });
    a.sendTerminalInput("t", { type: "input", data: "[A" });
    a.sendTerminalInput("t", { type: "input", data: "🌲漢字" });
    a.sendTerminalInput("t", { type: "resize", cols: 90, rows: 30 });
    await until(() => calls("terminal.resize").length === 1);
    expect(calls("terminal.input").map((m) => m.params)).toEqual([
      { id: "t", data: "[A" },
      { id: "t", data: "🌲漢字" },
    ]);
    release();
    b.sendTerminalInput("t", { type: "resize", cols: 60, rows: 20 });
    await until(() => calls("terminal.resize").length === 2);
    const launch = calls("terminal.session.create")[0].params as Json;
    expect(launch.defaultColors).toEqual(colors);
    const firstClaim = calls("terminal.resize")[0].params as Json;
    const secondClaim = calls("terminal.resize")[1].params as Json;
    expect(firstClaim.client).toBeTruthy();
    expect(launch.client).toBe(firstClaim.client);
    expect(secondClaim.client).not.toBe(firstClaim.client);
    daemon.dropClients();
    await until(() => calls("host.info").length >= 4 && a.isConnected && b.isConnected);
    a.sendTerminalInput("t", { type: "resize", cols: 91, rows: 31, intent: "update" });
    a.sendTerminalInput("t", { type: "palette", defaultColors: colors, intent: "update" });
    await until(() => calls("terminal.palette").length === 1);
    expect(calls("terminal.resize")[2].params).toMatchObject({
      client: firstClaim.client,
      intent: "update",
    });
    expect(calls("terminal.palette")[0].params).toMatchObject({
      client: firstClaim.client,
      intent: "update",
    });
  });

  it("gates terminal colors and mouse independently from keyboard and resize", async () => {
    const defaultColors = { foreground: "#ffffff", background: "#000000" };
    const mouse = { type: "mouse" as const, row: 2, col: 4, action: "down" as const, button: 1 };
    daemon.methods.set("host.info", (_, msg) => ({
      id: msg.host ?? "host-a",
      name: "peer",
      version: "1",
      protocol: 1,
      capabilities: msg.host
        ? ["terminal_create_cwd"]
        : ["terminal_palette", "terminal_session_commands"],
    }));
    daemon.topics.set("hosts", { snapshot: () => [{ id: "host-b", reachable: true }] });
    for (const method of [
      "terminal.palette",
      "terminal.mouse",
      "terminal.input",
      "terminal.resize",
    ])
      daemon.methods.set(method, () => ({}));
    const origin = client();
    await origin.connect();
    const routed = client({
      transportFactory: createHostChannelTransport(origin, "host-b", "test", null),
    });
    await routed.connect();
    for (const c of [origin, routed]) {
      expect((await c.createTerminal("/repo")).error).toMatch(/Update the host/);
      c.sendTerminalInput("t", { type: "palette", defaultColors, intent: "update" });
      c.sendTerminalInput("t", mouse);
      c.sendTerminalInput("t", { type: "input", data: "ok" });
      c.sendTerminalInput("t", { type: "resize", cols: 80, rows: 24 });
    }
    await until(() => calls("terminal.resize").length === 2);
    expect(calls("terminal.session.create")).toEqual([]);
    expect(calls("terminal.input").map((m) => m.host)).toEqual([undefined, "host-b"]);
    expect(calls("terminal.mouse")).toEqual([]);
    const resize = calls("terminal.resize")[0].params as Json;
    expect(resize.client).toBeTruthy();
    expect(calls("terminal.palette").map((m) => [m.host, m.params])).toEqual([
      [undefined, { id: "t", defaultColors, intent: "update", client: resize.client }],
    ]);
  });

  it("preserves a matching clone failure, rejects a disconnect and retries only on request", async () => {
    const input = {
      repo: "https://alice:private@git.example/org/repo.git",
      targetDirectory: "/projects",
    };
    const failure = {
      requestId: "first",
      repo: "org/repo",
      checkoutPath: "/projects/repo",
      project: null,
      error: "occupied",
    };
    daemon.methods.set("project.clone.github", (p) => {
      if (p.requestId === "lost") {
        daemon.dropClients();
        return;
      }
      if (p.requestId === "again")
        return {
          ...failure,
          requestId: "again",
          project: {
            projectId: "p",
            projectKey: "root:id",
            projectRootPath: "/projects/repo",
            projectKind: "git",
            projectDisplayName: "repo",
          },
          error: null,
        };
      throw new FakeError("conflict", "unavailable", { cloneFailure: failure });
    });
    const c = client();
    await c.connect();
    expect(await c.cloneGithubProject(input, "first")).toEqual(failure);
    expect(await c.cloneGithubProject(input, "other")).toEqual({
      requestId: "other",
      repo: "https://***@git.example/org/repo.git",
      checkoutPath: null,
      project: null,
      error: "unavailable",
    });
    await expect(c.cloneGithubProject(input, "lost")).rejects.toThrow();
    await until(() => c.isConnected);
    expect((await c.cloneGithubProject(input, "again")).project?.projectId).toBe("p");
    expect(calls("project.clone.github").map((m) => (m.params as Json).requestId)).toEqual([
      "first",
      "other",
      "lost",
      "again",
    ]);
    expect(calls("project.list")).toEqual([]);
    expect(calls("workspace.list")).toEqual([]);
  });

  it("requires a host update for missing native operations", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "old",
      version: "0.1.0",
      protocol: 1,
      capabilities: [],
    }));
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.features?.workspaceFileEditing).toBe(false);
    await expect(c.clearAgentAttention("a")).rejects.toThrow("Update the host");
    await expect(c.readProjectConfig("/repo")).rejects.toThrow("Update the host");
    expect(calls("attention.mark_read")).toEqual([]);
    expect(calls("project.config.read")).toEqual([]);
    expect((await c.createTerminal("/repo")).error).toMatch(/Update the host/);
    expect(
      (await c.cloneGithubProject({ repo: "org/repo", targetDirectory: "/projects" })).error,
    ).toMatch(/Update the host/);
    for (const method of [
      "terminal.create",
      "project.clone.github",
      "project.clone",
      "workspace.list",
    ])
      expect(calls(method)).toEqual([]);
  });

  it("keeps agents without a workspace in directory lookups and history with null placement", async () => {
    agents.upsert({ ...agent("orphan"), workspace_id: "gone" }, { skipSend: true });
    agents.upsert(agent("placed"), { skipSend: true });
    const c = client();
    await c.connect();
    expect((await c.fetchAgent("orphan"))?.project).toBeNull();
    expect((await c.fetchAgent("placed"))?.project?.projectKey).toBe(workspace.project_id);
    const history = await c.fetchAgentHistory({ search: "orphan" });
    expect(history.entries).toMatchObject([{ agent: { id: "orphan" }, project: null }]);
    expect((await c.fetchAgentHistory({ search: "missing" })).entries).toEqual([]);
  });

  it("maps refresh, rename, delete, close and history onto agent and terminal calls", async () => {
    const archived = { ...agent("a2"), archived: true, title: "old work", updated_at: 20 };
    agents.upsert(agent("a1"), { skipSend: true });
    agents.upsert(archived, { skipSend: true });
    for (const m of [
      "agent.session.reload",
      "agent.unarchive",
      "agent.rename",
      "agent.delete",
      "agent.archive",
    ])
      daemon.methods.set(m, (p) => ({ ...agent(p.id as string), updated_at: 50 }));
    daemon.methods.set("terminal.session.close", (p) => ({
      ...p,
      success: p.terminalId !== "gone",
    }));
    const c = client();
    await c.connect();

    const history = await c.fetchAgentHistory({ page: { limit: 200 } });
    expect(history.entries.map((e) => e.agent.id)).toEqual(["a2", "a1"]);
    expect(history.pageInfo.hasMore).toBe(false);
    const found = await c.fetchAgentHistory({ search: "OLD" });
    expect(found.entries.map((e) => e.agent.id)).toEqual(["a2"]);

    await c.refreshAgent("a1");
    await c.refreshAgent("a2");
    expect(calls("agent.session.reload").map((m) => m.params)).toEqual([{ id: "a1" }]);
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

describe("child agents", () => {
  it("splits a host-qualified parent into the app's parent labels", () => {
    const child = { ...agent("a2"), parent: "host-a/a1" };
    expect(toAgentSnapshot(child).labels).toEqual({
      "paseo.parent-agent-id": "a1",
      "paseo.parent-server-id": "host-a",
    });
    // The app reads them back as the parent's address on its host.
    expect(getParentAddressFromLabels(toAgentSnapshot(child).labels, "host-a")).toEqual({
      serverId: "host-a",
      agentId: "a1",
    });
    expect(toAgentSnapshot({ ...agent("a3"), parent: "a1" }).labels).toEqual({
      "paseo.parent-agent-id": "a1",
    });
    expect(toAgentSnapshot(agent("a4")).labels).toEqual({});
  });

  it("maps open tabs onto the app's open-tab labels", () => {
    const child = { ...agent("a2"), parent: "host-a/a1", open_tabs: ["c1", "c2"] };
    expect(toAgentSnapshot(child).labels).toMatchObject({
      "paseo.open-agent-tab.c1": "true",
      "paseo.open-agent-tab.c2": "true",
    });
  });

  it("validates labels before sending a rename or an open-tab update", async () => {
    daemon.methods.set("agent.tab.set", (p) => ({ ...agent(p.id as string) }));
    const c = client();
    await c.connect();
    await expect(
      c.updateAgent("a2", {
        name: "Rename",
        labels: { "paseo.open-agent-tab.c1": "true", "other.label": "x" },
      }),
    ).rejects.toMatchObject({ code: "unsupported" });
    expect(calls("agent.rename")).toHaveLength(0);
    expect(calls("agent.tab.set")).toHaveLength(0);
    await c.updateAgent("a2", {
      labels: {
        "paseo.open-agent-tab.c1": "true",
        "paseo.open-agent-tab.c2": "false",
      },
    });
    expect(calls("agent.tab.set").map((m) => m.params)).toEqual([
      { id: "a2", client: "c1", open: true },
      { id: "a2", client: "c2", open: false },
    ]);
  });
});

describe("background work", () => {
  let tasks: Map<string, Json[]>;

  beforeEach(() => {
    tasks = new Map([
      [
        "codex",
        [
          {
            id: "bg1",
            kind: "shell",
            command: "npm run dev",
            description: "Dev server",
            pid: 7,
            started_at: 1_796_400_481_123,
            can_stop: true,
          },
        ],
      ],
    ]);
    agents.upsert({ ...agent("codex"), capabilities: ["background_tasks"] }, { skipSend: true });
    agents.upsert(agent("claude"), { skipSend: true });
    daemon.methods.set("agent.tasks", (p) => {
      const list = tasks.get(String(p.id));
      if (!list)
        throw new FakeError("unsupported", "provider claude does not report background tasks");
      return { tasks: list };
    });
    daemon.methods.set("agent.task.stop", stopTask);
    daemon.topics.set("agent.tasks", { snapshot: (p) => tasks.get(String(p.id)) ?? [] });
  });

  function stopTask(p: Json): unknown {
    const list = tasks.get(String(p.id)) ?? [];
    const left = list.filter((t) => t.id !== p.task_id);
    if (left.length === list.length) throw new FakeError("not_found", "no task");
    tasks.set(String(p.id), left);
    return { ok: true };
  }

  it("turns on the features and lists tasks as stoppable work, empty without the capability", async () => {
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.features).toMatchObject({
      agentBackgroundWork: true,
      agentBackgroundWorkStop: true,
    });
    const items = await c.listAgentBackgroundWork("codex");
    expect(items).toEqual([
      {
        id: "bg1",
        kind: "shell",
        description: "Dev server",
        command: "npm run dev",
        startedAt: new Date(1_796_400_481_123).toISOString(),
        canStop: true,
        stopToken: "bg1",
      },
    ]);
    expect(await c.listAgentBackgroundWork("claude")).toEqual([]);
    await c.stopAgentBackgroundWork("codex", items[0]);
    expect(calls("agent.task.stop")[0].params).toEqual({ id: "codex", task_id: "bg1" });
    expect(await c.listAgentBackgroundWork("codex")).toEqual([]);
  });

  it("only exposes Stop when the provider explicitly reports can_stop", async () => {
    tasks.set("codex", [
      { id: "m1", kind: "monitor", command: "tail -f log", started_at: 1 },
      { id: "o1", kind: "other", started_at: 2 },
      { id: "m2", kind: "monitor", started_at: 3, can_stop: false },
      { id: "o2", kind: "other", started_at: 4, can_stop: true },
    ]);
    const c = client();
    await c.connect();
    const items = await c.listAgentBackgroundWork("codex");
    expect(items.map((i) => [i.id, i.canStop, i.description])).toEqual([
      ["m1", false, null],
      ["o1", false, null],
      ["m2", false, null],
      ["o2", true, null],
    ]);
  });

  it("counts the agent's background tasks on its snapshot, except when archived", () => {
    expect(toAgentSnapshot({ ...agent("a1"), background_tasks: 2 }).waitingOn).toBe(2);
    expect(toAgentSnapshot({ ...agent("a1"), background_tasks: 2 }).backgroundWork).toEqual({
      count: 2,
    });
    expect(toAgentSnapshot(agent("a1")).backgroundWork).toBeUndefined();
    expect(
      toAgentSnapshot({ ...agent("a1"), background_tasks: 2, archived: true }).backgroundWork,
    ).toBeUndefined();
  });

  it("subscribes to listed agents and sends topic snapshots and deltas without polling", async () => {
    const c = client();
    await c.connect();
    const sub = c.observeAgentBackgroundWork();
    const updates: { agentId: string; items: { id: string }[] }[] = [];
    let snapshots = 0;
    sub.subscribe({
      snapshot: () => snapshots++,
      update: (m) => {
        if (m.type === "agent.background_work.update") updates.push(m.payload);
      },
    });
    expect(snapshots).toBe(1);
    await c.listAgentBackgroundWork("codex");
    await c.listAgentBackgroundWork("claude");
    const second = c.observeAgentBackgroundWork({ agentId: "codex" });
    second.subscribe({ snapshot: () => {}, update: () => {}, error: () => {} });
    await until(() => daemon.subscribers("agent.tasks") === 1);
    tasks.get("codex")!.push({ id: "bg2", kind: "shell", started_at: 2 });
    daemon.publish("agent.tasks", { id: "codex" }, tasks.get("codex")!);
    await until(() => updates.at(-1)?.items[1]?.id === "bg2");
    const latest = updates.at(-1)!;
    expect(latest.agentId).toBe("codex");
    expect(latest.items.map((i) => i.id)).toEqual(["bg1", "bg2"]);

    // Stopping emits the updated list on the same topic.
    await c.stopAgentBackgroundWork("codex", latest.items[0] as never);
    tasks.set(
      "codex",
      tasks.get("codex")!.filter((task) => task.id !== "bg1"),
    );
    daemon.publish("agent.tasks", { id: "codex" }, tasks.get("codex")!);
    await until(() => updates.at(-1)?.items[0]?.id === "bg2");
    expect(updates.at(-1)?.items.map((i) => i.id)).toEqual(["bg2"]);
    // An agent without the capability gets no subscription.
    expect(calls("agent.tasks").filter((m) => (m.params as Json).id === "claude")).toHaveLength(1);

    await sub.release();
    await until(() => daemon.subscribers("agent.tasks") === 1);
    await second.release();
    await until(() => daemon.subscribers("agent.tasks") === 0);
    const listed = calls("agent.tasks").length;
    tasks.get("codex")!.push({ id: "bg3", kind: "shell", started_at: 3 });
    await new Promise((r) => setTimeout(r, 30));
    expect(calls("agent.tasks")).toHaveLength(listed);
    expect(updates.at(-1)?.items.map((i) => i.id)).toEqual(["bg2"]);
  });

  it("releases each agent topic when its final observer closes", async () => {
    tasks.set("other", [{ id: "other-task", kind: "other", started_at: 4 }]);
    agents.upsert({ ...agent("other"), capabilities: ["background_tasks"] }, { skipSend: true });
    const c = client();
    await c.connect();
    const codex = c.observeAgentBackgroundWork({ agentId: "codex" });
    const other = c.observeAgentBackgroundWork({ agentId: "other" });
    const codexUpdates: { agentId: string; items: { id: string }[] }[] = [];
    const otherUpdates: { agentId: string; items: { id: string }[] }[] = [];
    codex.subscribe({
      snapshot: () => {},
      update: (m) => {
        if (m.type === "agent.background_work.update") codexUpdates.push(m.payload);
      },
      error: () => {},
    });
    other.subscribe({
      snapshot: () => {},
      update: (m) => {
        if (m.type === "agent.background_work.update") otherUpdates.push(m.payload);
      },
      error: () => {},
    });
    await until(() => daemon.subscribers("agent.tasks") === 2);
    await until(() => codexUpdates.length > 0 && otherUpdates.length > 0);
    const codexCountBeforeRelease = codexUpdates.length;

    await codex.release();
    await until(() => daemon.subscribers("agent.tasks") === 1);
    daemon.publish("agent.tasks", { id: "codex" }, [{ id: "late", kind: "shell", started_at: 5 }]);
    daemon.publish("agent.tasks", { id: "other" }, [
      { id: "other-task", kind: "other", started_at: 4 },
    ]);
    await until(() => otherUpdates.length > 0);
    expect(codexUpdates).toHaveLength(codexCountBeforeRelease);
    expect(otherUpdates.every((entry) => entry.agentId === "other")).toBe(true);

    await other.release();
    await until(() => daemon.subscribers("agent.tasks") === 0);
  });
});

describe("bookmark suggestions", () => {
  it("keeps the Git base branch picker gated and never returns bookmarks for exact refs", async () => {
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.features?.workspaceBaseBranch).toBeUndefined();
    const result = await c.getBranchSuggestions({ cwd: "/repo", refMode: "exact" });
    expect(result.error).toContain("Exact Git refs");
    expect(calls("jj.bookmarks")).toHaveLength(0);
  });

  it("lists local bookmarks, then remotes the local list lacks as name@remote", async () => {
    daemon.methods.set("jj.bookmarks", () => [
      {
        name: "main",
        change_id: "kp",
        conflict: false,
        remotes: [
          { remote: "origin", change_id: "kp", tracked: true, synced: true },
          { remote: "upstream", change_id: "mm", tracked: false, synced: false },
        ],
      },
      { name: "feature-x", change_id: "uo", conflict: false, remotes: [] },
      {
        name: "old",
        conflict: false,
        remotes: [{ remote: "origin", change_id: "zz", tracked: false, synced: false }],
      },
    ]);
    const c = client();
    await c.connect();
    const all = await c.getBranchSuggestions({ cwd: "/repo" });
    expect(calls("jj.bookmarks")[0].params).toEqual({ workspace_id: "w1" });
    expect(all.error).toBeNull();
    expect(all.branches).toEqual(["main", "feature-x", "main@upstream", "old@origin"]);
    expect(all.branchDetails).toEqual([
      { name: "main", hasLocal: true, hasRemote: true, committerDate: 0 },
      { name: "feature-x", hasLocal: true, hasRemote: false, committerDate: 0 },
      { name: "main@upstream", hasLocal: false, hasRemote: true, committerDate: 0 },
      { name: "old@origin", hasLocal: false, hasRemote: true, committerDate: 0 },
    ]);
    // The filter is a case-insensitive substring match.
    expect((await c.getBranchSuggestions({ cwd: "/repo", query: "MAIN" })).branches).toEqual([
      "main",
      "main@upstream",
    ]);
    expect((await c.getBranchSuggestions({ cwd: "/repo", limit: 2 })).branches).toEqual([
      "main",
      "feature-x",
    ]);
  });
});

describe("app flows", () => {
  it("creates independent local workspaces and lists the project's existing checkouts", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "test",
      protocol: 1,
      capabilities: ["workspace_multiplicity"],
    }));
    daemon.methods.set("workspace.create_local", (p) => ({
      ...workspace,
      id: "second",
      kind: "main",
      path: p.path,
      title: p.title,
    }));
    daemon.methods.set("project.checkouts", () => [
      { path: "/repo", created_at: 1 },
      { path: "/other", created_at: 2 },
    ]);
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage()?.features?.workspaceMultiplicity === true);
    const result = await c.createWorkspace({
      source: { kind: "directory", path: "/repo", projectId: "p1" },
      title: "Review",
      idempotencyKey: "local-create",
    });
    expect(calls("workspace.create_local")[0].params).toEqual({
      project_id: "p1",
      path: "/repo",
      title: "Review",
      op: "local-create",
    });
    expect(result.workspace).toMatchObject({
      id: "second",
      workspaceDirectory: "/repo",
      workspaceKind: "local_checkout",
      title: "Review",
    });
    expect(calls("project.open")).toHaveLength(0);
    expect(calls("workspace.create")).toHaveLength(0);
    expect(await c.listCheckoutWorktrees("/repo")).toMatchObject([
      { path: "/repo", containsCwd: true },
      { path: "/other", containsCwd: false },
    ]);
  });

  it("adds a project", async () => {
    const other: Project = { id: "p2", path: "/other", name: "", created_at: 2 };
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
    const missing = await c.addProject("/missing").catch((error: unknown) => error);
    // The app tells a refusal from a lost connection by this class.
    expect(missing).toBeInstanceOf(ProjectAddError);
    expect(missing).toMatchObject({
      reason: "no such directory",
      errorCode: "directory_not_found",
    });
  });

  it("reports the main workspace an added project opened", async () => {
    const other: Project = { id: "p2", path: "/other", name: "", created_at: 2 };
    const main = { id: "wks-main" } as Workspace;
    daemon.methods.set("project.open", () => ({ project: other, workspace: main }));
    const c = client();
    await c.connect();
    const added = await c.addProject("/other");
    expect(added.error).toBeNull();
    expect(added.workspaceId).toBe("wks-main");
  });

  it("rejects managed directories before attempting a worktree", async () => {
    const c = client();
    await c.connect();
    await expect(c.createWorkspace({ source: { kind: "managed_directory" } })).rejects.toThrow(
      "Managed directories are not supported by this host",
    );
    expect(calls("workspace.create")).toHaveLength(0);
  });

  it("streams creation snapshots so the app can navigate to a new workspace", async () => {
    const wt: Workspace = {
      ...workspace,
      id: "w2",
      kind: "added",
      path: "/wt/x",
      bookmark: "x",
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
      on: "main",
      bookmark: "x",
      op: "op-ws",
    });
    await c.createWorkspace({
      source: { kind: "worktree", action: "checkout", projectId: "p1", refName: "feat" },
      agent: { provider: "claude", initialPrompt: "hi" },
    } as Parameters<DaemonClient["createWorkspace"]>[0]);
    expect(calls("workspace.create")[1].params).toEqual({
      project_id: "p1",
      on: "feat",
      bookmark: "feat",
    });
    // A remote bookmark is the starting point only; the daemon tracks it.
    await c.createWorkspace({
      source: { kind: "worktree", action: "checkout", projectId: "p1", refName: "feat@origin" },
      agent: { provider: "claude", initialPrompt: "hi" },
    } as Parameters<DaemonClient["createWorkspace"]>[0]);
    expect(calls("workspace.create")[2].params).toEqual({ project_id: "p1", on: "feat@origin" });
    // Git accepts "@" in a branch name, so a local one is continued like any other.
    daemon.methods.set("jj.bookmarks", () => [
      { name: "user@host", change_id: "c1", commit_id: "1", conflict: false, remotes: [] },
    ]);
    await c.createWorkspace({
      source: {
        kind: "worktree",
        action: "checkout",
        cwd: "/repo",
        projectId: "p1",
        refName: "user@host",
      },
      agent: { provider: "claude", initialPrompt: "hi" },
    } as Parameters<DaemonClient["createWorkspace"]>[0]);
    expect(calls("workspace.create")[3].params).toEqual({
      project_id: "p1",
      on: "user@host",
      bookmark: "user@host",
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

  it("recovers a timed-out workspace create with the same op before creating its first agent", async () => {
    const wt: Workspace = {
      ...workspace,
      id: "w2",
      kind: "added",
      path: "/wt/x",
      bookmark: "x",
      title: "x",
    };
    let createAttempt = 0;
    daemon.methods.set("workspace.create", async () => {
      createAttempt += 1;
      if (createAttempt === 1) await new Promise((resolve) => setTimeout(resolve, 60));
      return wt;
    });
    daemon.methods.set("agent.create", (params) => ({ ...agent("a1"), ...params, id: "a1" }));
    const c = client({ workspaceCreateTimeoutMs: 20 });
    await c.connect();

    const created = await c.createWorkspace({
      source: {
        kind: "worktree",
        action: "branch-off",
        projectId: "p1",
        branchName: "x",
        baseBranch: "main",
      },
      idempotencyKey: "op-slow-create",
      agent: { provider: "claude", initialPrompt: "start once" },
    } as Parameters<DaemonClient["createWorkspace"]>[0]);

    expect(created.workspace?.id).toBe("w2");
    expect(calls("workspace.create")).toHaveLength(2);
    expect(calls("workspace.create").map((call) => call.params)).toEqual([
      { project_id: "p1", on: "main", bookmark: "x", op: "op-slow-create" },
      { project_id: "p1", on: "main", bookmark: "x", op: "op-slow-create" },
    ]);
    expect(calls("agent.create")).toHaveLength(1);
    expect(calls("agent.create")[0].params).toMatchObject({ workspace_id: "w2" });
  });

  it("does not retry a timed-out workspace create without an idempotency op", async () => {
    const wt: Workspace = {
      ...workspace,
      id: "w2",
      kind: "added",
      path: "/wt/x",
      bookmark: "x",
      title: "x",
    };
    daemon.methods.set("workspace.create", async () => {
      await new Promise((resolve) => setTimeout(resolve, 60));
      return wt;
    });
    daemon.methods.set("agent.create", (params) => ({ ...agent("a1"), ...params, id: "a1" }));
    const c = client({ workspaceCreateTimeoutMs: 20 });
    await c.connect();

    await expect(
      c.createWorkspace({
        source: {
          kind: "worktree",
          action: "branch-off",
          projectId: "p1",
          branchName: "x",
          baseBranch: "main",
        },
        agent: { provider: "claude", initialPrompt: "start once" },
      } as Parameters<DaemonClient["createWorkspace"]>[0]),
    ).rejects.toMatchObject({ code: "DAEMON_REQUEST_TIMEOUT" });

    expect(calls("workspace.create")).toHaveLength(1);
    expect(calls("workspace.create")[0].params).not.toHaveProperty("op");
    expect(calls("agent.create")).toHaveLength(0);
  });

  it("reports a failed agent stage and rethrows", async () => {
    const wt: Workspace = { ...workspace, id: "w2", kind: "added", path: "/wt/x" };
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
});

describe("v1 mappings", () => {
  const worktree: Workspace = {
    ...workspace,
    id: "w2",
    kind: "added",
    path: "/wt/x",
    bookmark: "x",
    title: "x",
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

  it("dates a new done workspace from creation before its first prompt", () => {
    expect(toWorkspaceDescriptor(workspace, project, "done", null)).toMatchObject({
      statusEnteredAt: new Date(workspace.created_at).toISOString(),
      activityAt: null,
      lastUserMessageAt: null,
      waitingOn: 0,
    });
  });

  it("maps an added jj workspace as a worktree whose branch is its bookmark", () => {
    const jjProject: Project = {
      id: "p1",
      path: "/repo",
      name: "repo",
      jj: { colocated: false },
      created_at: 1,
    };
    expect(toWorkspaceDescriptor(worktree, jjProject, "running" as never, null)).toMatchObject({
      workspaceKind: "worktree",
      projectKind: "git",
      gitRuntime: { currentBranch: "x" },
    });
    const plain: Project = { id: "p2", path: "/plain", name: "plain", created_at: 1 };
    const main: Workspace = { ...workspace, project_id: "p2", path: "/plain", jj: undefined };
    expect(toWorkspaceDescriptor(main, plain, "running" as never, null)).toMatchObject({
      workspaceKind: "directory",
      projectKind: "directory",
    });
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
      projectRemove: true,
      projectGithubClone: true,
      skillManagement: true,
    });
    const features = c.getLastServerInfoMessage()!.features as Record<string, unknown>;
    expect(features["terminal-size-ownership"]).toBe(true);
    expect(features["terminal-grapheme-widths"]).toBeUndefined();
  });

  it("removes projects", async () => {
    daemon.methods.set("project.remove", () => ({ ok: true }));
    const c = client();
    await c.connect();

    expect(await c.removeProject("p1")).toEqual({ removedWorkspaceIds: ["w1"] });
    expect(calls("project.remove")[0].params).toEqual({ id: "p1" });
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

  it("gates notify and project trust with features", async () => {
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()!.features).toMatchObject({
      ntfyNotifications: true,
      projectTrust: true,
    });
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

  // TS #12475: retired copies are offered for removal and never count as an installation.
  it("offers retired skills for confirmed removal without making them selectable", async () => {
    const retired = {
      name: "paseo-loop",
      description: "",
      custom: false,
      selected: false,
      state: "installed",
      retired: true,
    };
    let skills: Json[] = [
      { name: "paseo", description: "", custom: false, selected: true, state: "not_installed" },
      retired,
    ];
    const list = () => ({ selection: { mode: "all" }, targets: ["~/.claude/skills"], skills });
    daemon.methods.set("skill.list", list);
    daemon.methods.set("skill.select", () => {
      skills = [{ ...skills[0], state: "installed" }];
      return list();
    });
    const c = client();
    await c.connect();
    expect(await c.getAgentSkillsStatus()).toEqual({
      state: "not-installed",
      ops: [
        { kind: "add", name: "paseo" },
        { kind: "delete", name: "paseo-loop" },
      ],
      available: ["paseo"],
      installed: ["paseo-loop"],
      selection: { mode: "all" },
    });

    const ask = await c.saveAgentSkillsSelection({ mode: "all" });
    expect(ask.confirmationRequired).toEqual({ removals: ["paseo-loop"] });
    expect(calls("skill.select")).toHaveLength(0);
    const saved = await c.saveAgentSkillsSelection({ mode: "all" }, ["paseo-loop"]);
    expect(calls("skill.select")[0].params).toEqual({
      mode: "all",
      confirmed_removals: ["paseo-loop"],
    });
    expect(saved).toMatchObject({
      state: "up-to-date",
      installed: ["paseo"],
      confirmationRequired: null,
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

  it("uses explicit empty answers and rejects unsupported legacy usage", async () => {
    const c = client();
    await c.connect();
    // No forge: no sign-in prompt.
    expect(await c.checkoutPrStatus("/repo")).toMatchObject({
      cwd: "/repo",
      status: null,
      authState: "no_remote",
    });
    expect(await c.listCheckoutWorktrees("/repo")).toEqual([]);
    expect(await c.stashList("/repo")).toMatchObject({ entries: [], error: null });
    expect(await c.getPluginCatalog()).toEqual([]);
    await expect(c.listProviderUsage()).rejects.toMatchObject({ code: "unsupported" });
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
    provider_instances: [{ id: "claude", label: "Claude (Work)" }],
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
    providerInstances: [{ id: "claude", label: "Claude (Work)" }],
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
      {
        id: "claude-usage",
        name: "Claude usage",
        path: "",
        builtin: true,
        enabled: true,
        status: "running",
        nativeStatus: "ok",
      },
      {
        id: "tunnel",
        name: "Tunnel",
        path: "",
        builtin: false,
        enabled: true,
        status: "failed",
        nativeStatus: "failed",
        error: "exit 1",
      },
      {
        id: "codex-usage",
        name: "Codex usage",
        path: "",
        builtin: true,
        enabled: false,
        status: "disabled",
        nativeStatus: "stopped",
      },
    ]);
  });

  it("manages native plugins and returns fresh daemon state and logs", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities: ["native_plugin_management"],
    }));
    let plugin = { id: "external", name: "External", builtin: false, enabled: true, status: "ok" };
    daemon.methods.set("plugin.list", () => ({ plugins: [plugin] }));
    daemon.methods.set("plugin.enable", () => {
      plugin = { ...plugin, enabled: true, status: "ok" };
      return {};
    });
    daemon.methods.set("plugin.disable", () => {
      plugin = { ...plugin, enabled: false, status: "stopped" };
      return {};
    });
    // Slower than a call timeout of 0 would allow.
    daemon.methods.set("plugin.reload", async () => {
      await new Promise((resolve) => setTimeout(resolve, 50));
      return { plugins: [] };
    });
    daemon.methods.set("plugin.logs", () => ({ lines: ["plugin started"] }));
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.features?.nativePluginManagement).toBe(true);
    expect(c.getLastServerInfoMessage()?.features?.pluginManagement).toBeUndefined();
    expect(await c.enablePlugin("external")).toMatchObject({
      id: "external",
      enabled: true,
      status: "running",
    });
    expect(await c.disablePlugin("external")).toMatchObject({
      id: "external",
      enabled: false,
      status: "disabled",
    });
    await c.enablePlugin("external");
    expect(await c.reloadPlugin("external")).toMatchObject({
      id: "external",
      enabled: true,
      status: "running",
    });
    const logs = await c.getPluginLogs("external");
    expect(logs).toHaveLength(1);
    expect(logs[0]).toMatchObject({ sequence: 0, stream: "stderr", message: "plugin started" });
    expect(calls("plugin.enable")[0].params).toEqual({ id: "external" });
    expect(calls("plugin.disable")[0].params).toEqual({ id: "external" });
    expect(calls("plugin.reload")[0].params).toEqual({ id: "external" });
    expect(calls("plugin.logs")[0].params).toEqual({ id: "external" });
  });
});

describe("QA fixes", () => {
  it("sets session options with agent.set_option", async () => {
    daemon.methods.set("agent.set_option", () => agent("a1"));
    agents.upsert({ ...agent("a1"), model: "default", capabilities: ["set_option"] });
    const c = client();
    await c.connect();
    // The app's agent feed reads the options again after each change (rust-agent-extras.ts).
    const called: string[] = [];
    const off = c.rustTopicSource().onCalled((method) => called.push(method));
    await c.setAgentOptions("a1", { effort: "high", plan_mode: true });
    await c.setAgentOptions("a1", { plan_mode: false });
    await c.setAgentThinkingOption("a1", "low");
    expect(calls("agent.set_option").map((m) => m.params)).toEqual([
      { id: "a1", key: "effort", value: "high" },
      { id: "a1", key: "plan_mode", value: "true" },
      { id: "a1", key: "plan_mode", value: "false" },
      { id: "a1", key: "thought_level", value: "low" },
    ]);
    expect(called).toEqual([
      "agent.set_option",
      "agent.set_option",
      "agent.set_option",
      "agent.get",
      "agent.set_option",
    ]);
    off();
    await expect(c.setAgentOptions("a1", { effort: null })).rejects.toThrow(/not supported/);
  });
});

describe("projects", () => {
  it("keys a project by the daemon's cross-host key so hosts group, else by its id", () => {
    const base = { path: "/repo", name: "repo", jj: { colocated: true }, created_at: 1 };
    expect(
      toProjectDescriptor({
        ...base,
        id: "p1",
        remote: "github.com/acme/repo",
        key: "remote:github.com/acme/repo",
      }).projectKey,
    ).toBe("remote:github.com/acme/repo");
    expect(toProjectDescriptor({ ...base, id: "p2", remote: "/srv/r.git" }).projectKey).toBe("p2");
  });
});

// ---- provider subagents
describe("provider subagents", () => {
  const sub = {
    id: "t1",
    title: "Explore",
    description: "Find the parser",
    status: "running",
    tool_call_id: "toolu_1",
    subtitle: "sonnet · high",
    created_at: 1000,
    updated_at: 2000,
  };
  const items = [
    { id: "t1:0", index: 0, kind: "user_message", data: { text: "go" }, created_at: 1000 },
    { id: "t1:1", index: 1, kind: "thought", data: { text: "hmm" }, created_at: 1100 },
    { id: "t1:2", index: 2, kind: "assistant_message", data: { text: "done" }, created_at: 1200 },
  ];

  function serve(list: { subagents: unknown[]; active: boolean }, archive = false): void {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities: ["provider_subagents", ...(archive ? ["provider_subagent_archive"] : [])],
    }));
    daemon.methods.set("agent.subagents", () => list);
    daemon.methods.set("agent.subagent.timeline", (p) => {
      const after = typeof p.after === "number" ? p.after : -1;
      const before = typeof p.before === "number" ? p.before : Number.POSITIVE_INFINITY;
      const inRange = items.filter((i) => i.index > after && i.index < before);
      const limit = typeof p.limit === "number" ? p.limit : 200;
      const page = typeof p.after === "number" ? inRange.slice(0, limit) : inRange.slice(-limit);
      return {
        items: page,
        has_older: (page[0]?.index ?? 0) > 0,
        has_newer: (page.at(-1)?.index ?? -1) < items.length - 1,
      };
    });
    agents.upsert(agent("a1", "running"), { skipSend: true });
  }

  it("advertises direct Undo without session reload", async () => {
    serve({ subagents: [], active: false });
    daemon.methods.set("agent.unarchive", () => agent("a1"));
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage()?.features?.providerSubagents === true);
    expect(c.getLastServerInfoMessage()?.features?.unarchiveAgent).toBe(true);
    expect(c.getLastServerInfoMessage()?.features?.providerSubagentArchive).toBeFalsy();
    await c.unarchiveAgent("a1");
    expect(calls("agent.unarchive")[0].params).toEqual({ id: "a1" });
    expect(calls("agent.session.reload")).toHaveLength(0);
  });

  it("reports failed bulk archives", async () => {
    daemon.methods.set("agent.archive", () => {
      throw new FakeError("not_found", "gone");
    });
    const c = client();
    await c.connect();
    expect((await c.closeItems({ agentIds: ["gone"] })).failedAgents).toEqual([
      { agentId: "gone", error: expect.stringContaining("gone") },
    ]);
  });

  it("archives nested finished children and hydrates archived timeline descriptors", async () => {
    const done = { ...sub, status: "completed", parent_subagent_id: "root", archived_at: 3000 };
    serve({ subagents: [done], active: false }, true);
    daemon.methods.set("agent.provider_subagents.archive", () => ({
      archived: [{ subagent_id: "t1", archived_at: 3000 }],
      skipped_ids: ["busy"],
    }));
    daemon.methods.set("agent.subagent.timeline", () => ({
      items,
      descriptor: done,
      has_newer: false,
      has_older: false,
    }));
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage()?.features?.providerSubagents === true);
    expect(c.getLastServerInfoMessage()?.features?.providerSubagentArchive).toBe(true);
    const archivedAt = new Date(3000).toISOString();
    const timeline = await c.fetchProviderSubagentTimeline("a1", "t1");
    expect(timeline.descriptor).toMatchObject({
      id: "t1",
      parentSubagentId: "root",
      provider: "claude",
      archivedAt,
    });
    const result = await c.archiveProviderSubagents("a1", {
      parentSubagentId: "root",
      subagentIds: ["t1", "busy"],
      requestId: "r",
    });
    expect(calls("agent.provider_subagents.archive")[0].params).toEqual({
      id: "a1",
      parent_subagent_id: "root",
      subagent_ids: ["t1", "busy"],
    });
    expect(result).toEqual({
      parentAgentId: "a1",
      requestId: "r",
      archived: [{ subagentId: "t1", archivedAt }],
      skippedIds: ["busy"],
      error: null,
    });
    const all = await c.listProviderSubagents("a1", { includeArchived: true });
    expect(calls("agent.subagents").at(-1)?.params).toMatchObject({ include_archived: true });
    expect(all.subagents).toEqual([timeline.descriptor]);
  });

  it.each([true, false])("projects archive updates for opted-in clients (%s)", async (optIn) => {
    const done = { ...sub, status: "completed" };
    serve({ subagents: [done], active: false }, true);
    let archived = false;
    daemon.methods.set("agent.subagents", (p) => {
      if (!archived) return { active: false, subagents: [done] };
      return {
        active: false,
        subagents: p.include_archived ? [{ ...done, archived_at: 3000 }] : [],
      };
    });
    const c = client({
      capabilities: { provider_subagent_archive: optIn },
      subagentPollMs: { idle: 10 },
    });
    const updates: unknown[] = [];
    c.on("agent.provider_subagents.update", (m) => updates.push(m.payload));
    await c.connect();
    await c.listProviderSubagents("a1");
    archived = true;
    await until(() => updates.length > 0, 2000);
    expect(updates[0]).toMatchObject(
      optIn
        ? { kind: "upsert", subagent: { id: "t1", archivedAt: new Date(3000).toISOString() } }
        : { kind: "remove", subagentId: "t1" },
    );
    expect((await c.listProviderSubagents("a1")).subagents).toEqual([]);
  });

  it("turns on the subagent features and maps the list", async () => {
    serve({ subagents: [sub], active: false });
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage()?.features?.providerSubagents === true);
    expect(c.getLastServerInfoMessage()!.features).toMatchObject({
      projectedSubagentTimeline: true,
      providerSubagentNesting: true,
    });
    const listed = await c.listProviderSubagents("a1");
    expect(calls("agent.subagents")[0].params).toMatchObject({ id: "a1" });
    expect(listed.subagents).toEqual([
      {
        id: "t1",
        parentAgentId: "a1",
        archivedAt: null,
        parentSubagentId: null,
        provider: "claude",
        title: "Explore",
        description: "Find the parser",
        status: "running",
        createdAt: new Date(1000).toISOString(),
        updatedAt: new Date(2000).toISOString(),
        toolCallId: "toolu_1",
        cwd: "/repo",
        subtitle: "sonnet · high",
      },
    ]);
  });

  it("pages a subagent timeline by seq cursors", async () => {
    serve({ subagents: [sub], active: false });
    const c = client();
    await c.connect();
    const tail = await c.fetchProviderSubagentTimeline("a1", "t1", { direction: "tail", limit: 2 });
    expect(tail.rows.map((r) => [r.seq, r.item.type])).toEqual([
      [2, "reasoning"],
      [3, "assistant_message"],
    ]);
    expect(tail).toMatchObject({
      epoch: "rs-transcript",
      hasOlder: true,
      hasNewer: false,
      startCursor: { seq: 2 },
      endCursor: { seq: 3 },
    });
    await c.fetchProviderSubagentTimeline("a1", "t1", {
      direction: "before",
      cursor: tail.startCursor!,
    });
    expect(calls("agent.subagent.timeline")[1].params).toMatchObject({ before: 1 });
    const foreign = await c.fetchProviderSubagentTimeline("a1", "t1", {
      direction: "after",
      cursor: { epoch: "other", seq: 2 },
    });
    expect(foreign).toMatchObject({ staleCursor: true, reset: true, direction: "tail" });
    expect(foreign.rows).toHaveLength(3);
    expect(foreign.rows[0].item).toEqual({ type: "user_message", text: "go", messageId: "t1:0" });
  });

  it("polls an active parent and pushes changed subagents", async () => {
    const list = { subagents: [sub] as unknown[], active: true };
    serve(list);
    const c = client();
    const updates: unknown[] = [];
    c.on("agent.provider_subagents.update", (m) => updates.push(m));
    await c.connect();
    await c.listProviderSubagents("a1");
    list.subagents = [{ ...sub, status: "completed", updated_at: 3000 }];
    await until(() => updates.length > 0, 5000);
    expect(updates[0]).toMatchObject({
      payload: { kind: "upsert", subagent: { id: "t1", status: "completed" } },
    });
  });

  it("pushes a subagent launched after the watch window without a new list", async () => {
    const list = { subagents: [] as unknown[], active: false };
    serve(list);
    const c = client({ subagentPollMs: { active: 10, idle: 10, idleAfterWatch: 30, watch: 40 } });
    const updates: unknown[] = [];
    c.on("agent.provider_subagents.update", (m) => updates.push(m));
    await c.connect();
    await c.listProviderSubagents("a1");
    await new Promise((resolve) => setTimeout(resolve, 200));
    list.subagents = [{ ...sub, id: "fork1", title: "fork", tool_call_id: "fork1" }];
    await until(() => updates.length > 0, 2000);
    expect(updates[0]).toMatchObject({
      payload: { kind: "upsert", subagent: { id: "fork1", title: "fork", status: "running" } },
    });
  });

  it("stops polling a parent the daemon no longer has", async () => {
    serve({ subagents: [], active: false });
    const c = client({ subagentPollMs: { active: 10, idle: 10, idleAfterWatch: 10, watch: 40 } });
    await c.connect();
    await c.listProviderSubagents("a1");
    daemon.methods.set("agent.subagents", () => {
      throw new FakeError("not_found", "no agent a1");
    });
    await until(() => calls("agent.subagents").length >= 2, 2000);
    const seen = calls("agent.subagents").length;
    await new Promise((resolve) => setTimeout(resolve, 150));
    expect(calls("agent.subagents").length).toBe(seen);
  });
});

describe("isLocalDaemonUrl", () => {
  it("is true for loopback hosts and Unix sockets, false for anything that leaves the machine", () => {
    expect(isLocalDaemonUrl("ws://127.0.0.1:6767/ws")).toBe(true);
    expect(isLocalDaemonUrl("ws://localhost:6767/ws")).toBe(true);
    expect(isLocalDaemonUrl("ws://[::1]:6767/ws")).toBe(true);
    expect(isLocalDaemonUrl("ws+unix:///tmp/paseo.sock:/ws")).toBe(true);
    expect(isLocalDaemonUrl("ws://bakery.entercontinuum.ai:6767/ws")).toBe(false);
    expect(isLocalDaemonUrl("ws://10.0.0.5:6767/ws")).toBe(false);
    expect(isLocalDaemonUrl("not a url")).toBe(false);
  });
});

describe("schedules on the Rust daemon", () => {
  const rsSchedule = (over: Json = {}): Json => ({
    id: "sch_1",
    definition: {
      name: "Nightly",
      prompt: "Check the queue",
      cadence: { type: "every", every_ms: 3_600_000 },
      target: { kind: "agent", agent_id: "agt_1" },
      max_runs: 5,
      expires_at: null,
    },
    heartbeat: false,
    next_at: Date.parse("2030-01-01T00:00:00Z"),
    paused: false,
    runs: 1,
    ...over,
  });
  const rsRun = (over: Json = {}): Json => ({
    id: "run_1",
    started_at: Date.parse("2029-12-31T23:00:00Z"),
    status: "succeeded",
    detail: "prm_1",
    ...over,
  });
  let schedules: Json[];
  beforeEach(() => {
    schedules = [rsSchedule(), rsSchedule({ id: "sch_hb", heartbeat: true })];
    daemon.methods.set("schedule.list", () => ({ schedules }));
    daemon.methods.set("schedule.logs", () => ({
      runs: [
        rsRun(),
        rsRun({ id: "run_0", status: "failed", detail: "boom" }),
        // Recorded by an RS daemon from before runs waited for the turn.
        rsRun({ id: "run_old", status: "sent" }),
        rsRun({ id: "run_cut", status: "interrupted", detail: "Daemon restarted" }),
      ],
    }));
  });

  it("lists schedules in the TS shape, leaving out heartbeats", async () => {
    const c = client();
    await c.connect();
    const payload = await c.scheduleList();
    expect(payload.error).toBeNull();
    expect(payload.schedules).toEqual([
      {
        id: "sch_1",
        name: "Nightly",
        prompt: "Check the queue",
        cadence: { type: "every", everyMs: 3_600_000 },
        target: { type: "agent", agentId: "agt_1" },
        status: "active",
        createdAt: new Date(0).toISOString(),
        updatedAt: new Date(0).toISOString(),
        nextRunAt: "2030-01-01T00:00:00.000Z",
        lastRunAt: null,
        pausedAt: null,
        expiresAt: null,
        maxRuns: 5,
      },
    ]);
  });

  it("reports paused and completed schedules and workspace targets with their cwd", async () => {
    schedules = [
      rsSchedule({ paused: true }),
      rsSchedule({ id: "sch_done", next_at: null }),
      rsSchedule({
        id: "sch_ws",
        definition: {
          name: "Ws",
          prompt: "p",
          cadence: { type: "cron", expression: "0 9 * * *", timezone: "UTC" },
          target: { kind: "workspace", workspace_id: "w1", provider: "codex" },
          max_runs: null,
          expires_at: null,
        },
      }),
    ];
    const c = client();
    await c.connect();
    const { schedules: list } = await c.scheduleList();
    expect(list.map((s) => s.status)).toEqual(["paused", "completed", "active"]);
    expect(list[0].nextRunAt).toBeNull();
    expect(list[2].cadence).toEqual({ type: "cron", expression: "0 9 * * *", timezone: "UTC" });
    expect(list[2].target).toEqual({
      type: "new-agent",
      config: { provider: "codex", cwd: "/repo" },
    });
  });

  it("inspects a schedule with its runs, and reports a missing one", async () => {
    const c = client();
    await c.connect();
    const found = await c.scheduleInspect({ id: "sch_1" });
    expect(found.error).toBeNull();
    expect(found.schedule?.runs.map((r) => [r.status, r.error])).toEqual([
      ["succeeded", null],
      ["failed", "boom"],
      ["succeeded", null],
      ["failed", "Daemon restarted"],
    ]);
    expect(found.schedule?.lastRunAt).toBe("2029-12-31T23:00:00.000Z");
    expect(await c.scheduleInspect({ id: "sch_nope" })).toEqual({
      requestId: expect.any(String),
      schedule: null,
      error: "schedule not found",
    });
  });

  it("creates an agent schedule, names it when the caller does not, and runs it on create", async () => {
    daemon.methods.set("schedule.create", (p) =>
      rsSchedule({ definition: { ...(p as Json), target: p.target } }),
    );
    daemon.methods.set("schedule.run_once", () => rsSchedule());
    const c = client();
    await c.connect();
    const payload = await c.scheduleCreate({
      prompt: "Check the queue",
      cadence: { type: "cron", expression: "0 9 * * *" },
      target: { type: "agent", agentId: "agt_1" },
      maxRuns: 3,
      expiresAt: "2031-01-01T00:00:00.000Z",
      runOnCreate: true,
    });
    expect(payload.error).toBeNull();
    const [sent] = calls("schedule.create");
    expect(sent.params).toMatchObject({
      prompt: "Check the queue",
      cadence: { type: "cron", expression: "0 9 * * *", timezone: null },
      target: { kind: "agent", agent_id: "agt_1" },
      max_runs: 3,
      expires_at: Date.parse("2031-01-01T00:00:00.000Z"),
    });
    expect(String((sent.params as Json).name)).toMatch(/^schedule-/);
    expect(calls("schedule.run_once")).toHaveLength(1);
  });

  it("refuses new-agent settings the Rust daemon cannot store, before creating anything", async () => {
    daemon.methods.set("schedule.create", () => rsSchedule());
    const c = client();
    await c.connect();
    const payload = await c.scheduleCreate({
      prompt: "p",
      cadence: { type: "cron", expression: "0 9 * * *" },
      target: { type: "new-agent", config: { provider: "codex", cwd: "/repo", model: "gpt-5" } },
    });
    expect(payload).toMatchObject({
      schedule: null,
      error: "not supported by this host: schedule model",
    });
    expect(calls("schedule.create")).toHaveLength(0);
  });

  it("creates a workspace schedule from the cwd of a known workspace", async () => {
    daemon.methods.set("schedule.create", (p) =>
      rsSchedule({ definition: { ...(p as Json), target: p.target } }),
    );
    const c = client();
    await c.connect();
    const payload = await c.scheduleCreate({
      name: "Review",
      prompt: "p",
      cadence: { type: "cron", expression: "0 9 * * *" },
      target: { type: "new-agent", config: { provider: "codex", cwd: "/repo" } },
    });
    expect(payload.error).toBeNull();
    expect(calls("schedule.create")[0].params).toMatchObject({
      name: "Review",
      target: { kind: "workspace", workspace_id: "w1", provider: "codex" },
    });
    const bad = await c.scheduleCreate({
      prompt: "p",
      cadence: { type: "cron", expression: "0 9 * * *" },
      target: { type: "new-agent", config: { provider: "codex", cwd: "/elsewhere" } },
    });
    expect(bad.error).toBe("No workspace at /elsewhere");
  });

  it("passes isolation and archive on finish through, and reads each run's workspace", async () => {
    daemon.methods.set("schedule.create", (p) =>
      rsSchedule({ definition: { ...(p as Json), target: p.target } }),
    );
    daemon.methods.set("schedule.update", () => rsSchedule());
    daemon.methods.set("schedule.logs", () => ({
      runs: [rsRun({ detail: null, workspace_id: "wks_run", agent_id: "agt_run" })],
    }));
    const c = client();
    await c.connect();
    const created = await c.scheduleCreate({
      prompt: "p",
      cadence: { type: "cron", expression: "0 9 * * *" },
      target: {
        type: "new-agent",
        config: { provider: "codex", cwd: "/repo", isolation: "worktree", archiveOnFinish: false },
      },
    });
    expect(created.error).toBeNull();
    expect(calls("schedule.create")[0].params).toMatchObject({
      target: {
        kind: "workspace",
        workspace_id: "w1",
        provider: "codex",
        isolation: "jj",
        archive_on_finish: false,
      },
    });
    expect(created.schedule?.target).toEqual({
      type: "new-agent",
      config: { provider: "codex", cwd: "/repo", isolation: "worktree", archiveOnFinish: false },
    });

    schedules = [
      rsSchedule({
        definition: {
          ...(rsSchedule().definition as Json),
          target: { kind: "workspace", workspace_id: "w1", provider: "codex", isolation: "local" },
        },
      }),
    ];
    const updated = await c.scheduleUpdate({
      id: "sch_1",
      newAgentConfig: { isolation: "worktree", archiveOnFinish: true },
    });
    expect(updated.error).toBeNull();
    expect(calls("schedule.update")[0].params).toEqual({
      id: "sch_1",
      isolation: "jj",
      archive_on_finish: true,
    });
    const [run] = updated.schedule?.runs ?? [];
    expect(run).toMatchObject({ workspaceId: "wks_run", agentId: "agt_run", error: null });
  });

  it("stores a schedule's mode where the daemon does, and refuses it elsewhere", async () => {
    daemon.methods.set("schedule.create", (p) =>
      rsSchedule({ definition: { ...(p as Json), target: p.target } }),
    );
    daemon.methods.set("schedule.update", () => rsSchedule());
    const create = (c: ReturnType<typeof client>) =>
      c.scheduleCreate({
        prompt: "p",
        cadence: { type: "cron", expression: "0 9 * * *" },
        target: {
          type: "new-agent",
          config: { provider: "codex", cwd: "/repo", modeId: "auto" },
        },
      });
    // An older daemon would drop the mode and still run the schedule.
    const old = client();
    await old.connect();
    expect((await create(old)).error).toBe("not supported by this host: schedule modeId");
    expect(calls("schedule.create")).toEqual([]);

    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.1.0",
      protocol: 1,
      capabilities: ["schedule_mode"],
    }));
    const c = client();
    await c.connect();
    const created = await create(c);
    expect(created.error).toBeNull();
    expect(calls("schedule.create")[0].params).toMatchObject({ target: { mode: "auto" } });
    expect(created.schedule?.target).toMatchObject({ config: { modeId: "auto" } });

    schedules = [
      rsSchedule({
        definition: {
          ...(rsSchedule().definition as Json),
          target: { kind: "workspace", workspace_id: "w1", provider: "codex", mode: "auto" },
        },
      }),
    ];
    for (const [modeId, mode] of [
      ["full-access", "full-access"],
      [null, null],
    ]) {
      expect(
        (await c.scheduleUpdate({ id: "sch_1", newAgentConfig: { modeId } })).error,
      ).toBeNull();
      expect(calls("schedule.update").at(-1)?.params).toEqual({ id: "sch_1", mode });
    }
  });

  it("pauses, resumes and deletes by id", async () => {
    daemon.methods.set("schedule.pause", () => ({}));
    daemon.methods.set("schedule.delete", () => ({}));
    const c = client();
    await c.connect();
    await c.schedulePause({ id: "sch_1" });
    expect(calls("schedule.pause").at(-1)?.params).toEqual({ id: "sch_1", paused: true });
    await c.scheduleResume({ id: "sch_1" });
    expect(calls("schedule.pause").at(-1)?.params).toEqual({ id: "sch_1", paused: false });
    expect(await c.scheduleDelete({ id: "sch_1" })).toMatchObject({
      scheduleId: "sch_1",
      error: null,
    });
    expect(calls("schedule.delete")[0].params).toEqual({ id: "sch_1" });
  });

  it("updates the fields the Rust daemon stores and refuses a config change it cannot store", async () => {
    daemon.methods.set("schedule.update", () => rsSchedule({ paused: true }));
    const c = client();
    await c.connect();
    const ok = await c.scheduleUpdate({
      id: "sch_1",
      name: null,
      prompt: "New prompt",
      cadence: { type: "cron", expression: "0 8 * * *" },
      maxRuns: null,
      expiresAt: "2031-01-01T00:00:00.000Z",
    });
    expect(ok.error).toBeNull();
    expect(ok.schedule?.status).toBe("paused");
    expect(calls("schedule.update")[0].params).toEqual({
      id: "sch_1",
      prompt: "New prompt",
      cadence: { type: "cron", expression: "0 8 * * *", timezone: null },
      max_runs: null,
      expires_at: Date.parse("2031-01-01T00:00:00.000Z"),
    });

    // The app's edit form sends the stored provider and cwd with empty model/mode: accepted.
    schedules = [
      rsSchedule({
        definition: {
          ...(rsSchedule().definition as Json),
          target: { kind: "workspace", workspace_id: "w1", provider: "codex" },
        },
      }),
    ];
    const same = await c.scheduleUpdate({
      id: "sch_1",
      prompt: "p",
      newAgentConfig: {
        provider: "codex",
        cwd: "/repo",
        model: null,
        modeId: null,
        thinkingOptionId: null,
        archiveOnFinish: true,
      },
    });
    expect(same.error).toBeNull();
    const moved = await c.scheduleUpdate({
      id: "sch_1",
      newAgentConfig: { provider: "claude", cwd: "/repo" },
    });
    expect(moved.error).toBe("not supported by this host: schedule provider or cwd");
  });

  it("runs a schedule now and returns it with its runs", async () => {
    daemon.methods.set("schedule.run_once", () => rsSchedule({ runs: 2 }));
    const c = client();
    await c.connect();
    const payload = await c.scheduleRunOnce({ id: "sch_1" });
    expect(payload.error).toBeNull();
    expect(calls("schedule.run_once")[0].params).toEqual({ id: "sch_1" });
    expect(payload.schedule?.runs).toHaveLength(4);
    expect(payload.schedule?.status).toBe("active");
  });
});

describe("provider installation", () => {
  function advertise(capabilities: string[]) {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "0.0.0-test",
      protocol: 1,
      capabilities,
    }));
  }

  it("leaves providerInstallation off when the host cannot inspect", async () => {
    const c = client();
    await c.connect();
    expect(c.getLastServerInfoMessage()?.features?.providerInstallation).toBeUndefined();
  });

  it("reads the installed version through provider.installation.inspect.request", async () => {
    advertise(["provider_cli_inspect"]);
    let version = "1.0.0";
    daemon.methods.set("provider.installation.inspect.request", (params) => {
      if (params.provider === "codex") {
        return {
          inspection: { status: "installed", version },
          can_update: true,
          verified: { adapter: "codex-acp 2.12.1", cli: "0.172.0" },
        };
      }
      if (params.provider === "claude") {
        return { inspection: { status: "not_installed" }, can_update: true };
      }
      return { inspection: null, can_update: false };
    });
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage()?.features?.providerInstallation === true);

    const first = await c.inspectProviderInstallation("codex");
    expect(first).toMatchObject({
      provider: "codex",
      installation: { inspection: { status: "installed", version: "1.0.0" } },
      error: null,
    });
    // canUpdate stays off: the RS update runs from the provider page's own button.
    expect(first.installation?.canUpdate).toBeUndefined();
    expect(first.installation?.verified).toEqual({ adapter: "codex-acp 2.12.1", cli: "0.172.0" });
    expect(calls("provider.installation.inspect.request")[0]?.params).toEqual({
      provider: "codex",
    });

    version = "2.0.0";
    const refreshed = await c.inspectProviderInstallation("codex", { refresh: true });
    expect(calls("provider.installation.inspect.request")[1]?.params).toEqual({
      provider: "codex",
      refresh: true,
    });
    expect(refreshed.installation?.inspection).toEqual({ status: "installed", version: "2.0.0" });

    expect((await c.inspectProviderInstallation("claude")).installation).toEqual({
      inspection: { status: "not_installed" },
    });
    expect((await c.inspectProviderInstallation("other")).installation).toBeNull();
  });

  it("checks and observes tracked updates without starting one until requested", async () => {
    advertise(["provider_cli_inspect", "provider_cli_update", "provider_update_tracking"]);
    const topic = "provider.installation.update";
    const params = { provider: "codex" };
    const running = {
      id: "u1",
      started_at: 1000,
      state: { status: "running" },
      output: [],
      truncated: false,
    };
    daemon.methods.set("provider.installation.inspect.request", () => ({
      inspection: { status: "installed", version: "1.0.0" },
      can_update: true,
    }));
    daemon.methods.set("provider.installation.check_updates.request", () => ({
      status: "available",
      versions: ["2.0.0"],
    }));
    daemon.methods.set("provider.installation.update.start", () => running);
    daemon.topics.set(topic, { snapshot: () => ({ update: null }) });
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage()?.features?.providerInstallation === true);
    expect(c.getLastServerInfoMessage()?.features).not.toHaveProperty("providerCliUpdate");
    expect((await c.inspectProviderInstallation("codex")).installation?.canUpdate).toBe(true);
    expect(await c.checkProviderUpdates("codex", { refresh: true })).toMatchObject({
      updateCheck: { status: "available", versions: ["2.0.0"] },
    });
    expect(calls("provider.installation.check_updates.request")[0]?.params).toEqual({
      ...params,
      refresh: true,
    });
    const snapshots: unknown[] = [];
    const sub = c.observeProviderUpdates("codex");
    sub.subscribe({ snapshot: (value) => snapshots.push(value.update), update: () => {} });
    await sub.ready;
    expect(snapshots).toEqual([null]);
    await expect(c.updateProvider("antigravity")).rejects.toThrow("not supported");
    expect(calls("provider.installation.update.start")).toHaveLength(0);
    expect(await c.updateProvider("codex", { requestId: "r" })).toMatchObject({
      requestId: "r",
      update: {
        operation: { status: "running", id: "u1", startedAt: new Date(1000).toISOString() },
      },
    });
    expect(calls("provider.installation.update.start")[0]?.params).toEqual(params);
    const output = [{ type: "stderr", text: "failed" }];
    daemon.publish(topic, params, { update: running });
    daemon.publish(topic, params, {
      update: {
        ...running,
        state: { status: "failed", finished_at: 2000, message: "exit 2" },
        output,
        truncated: true,
      },
    });
    daemon.publish(topic, params, { update: null });
    await until(() => snapshots.length === 4);
    expect(snapshots[1]).toMatchObject({ operation: { status: "running" } });
    expect(snapshots[2]).toMatchObject({
      operation: { status: "failed", message: "exit 2", finishedAt: new Date(2000).toISOString() },
      output,
      truncated: true,
    });
    expect(snapshots[3]).toBeNull();
    await sub.release();
  });

  it("leaves checks and tracking unavailable on inspection-only hosts", async () => {
    advertise(["provider_cli_inspect"]);
    const c = client();
    await c.connect();
    expect(await c.checkProviderUpdates("codex")).toMatchObject({
      provider: "codex",
      updateCheck: null,
      error: null,
    });
    const subscription = c.observeProviderUpdates("codex");
    const snapshot = await subscription.ready;
    expect(snapshot).toMatchObject({ provider: "codex", update: null, error: null });
    await subscription.release();
  });
});

describe("hidden", () => {
  it("advertises hidden items only when the host has the capability", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "test",
      protocol: 1,
      capabilities: ["hidden_items"],
    }));
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage()?.features?.hiddenItems === true);
  });

  it("does not advertise hidden items on a host without the capability", async () => {
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage() !== null);
    expect(c.getLastServerInfoMessage()?.features?.hiddenItems).toBeUndefined();
  });

  it("carries the hidden flag on agents and workspaces, and leaves it off when false", () => {
    expect(toAgentSnapshot({ ...agent("a1"), hidden: true }).hidden).toBe(true);
    expect(toAgentSnapshot(agent("a1")).hidden).toBeUndefined();
    const hidden: Workspace = { ...workspace, hidden: true };
    expect(toWorkspaceDescriptor(hidden, project, "running" as never, null).hidden).toBe(true);
    expect(
      toWorkspaceDescriptor({ ...hidden, hidden: undefined }, project, "running" as never, null)
        .hidden,
    ).toBeUndefined();
  });
});

describe("background", () => {
  it("supports background workspaces only when the host advertises the capability", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "test",
      protocol: 1,
      capabilities: ["background_workspaces"],
    }));
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage()?.features?.backgroundWorkspaces === true);
    expect(c.supportsBackgroundWorkspaces()).toBe(true);
    expect(c.getLastServerInfoMessage()?.features?.backgroundAgents).toBe(true);
  });

  it("does not support background workspaces on a host without the capability", async () => {
    daemon.methods.set("host.info", () => ({
      id: "host-a",
      name: "laptop",
      version: "test",
      protocol: 1,
      capabilities: [],
    }));
    const c = client();
    await c.connect();
    await until(() => c.getLastServerInfoMessage() !== null);
    expect(c.supportsBackgroundWorkspaces()).toBe(false);
  });
});

it("creates a managed directory without project placement", async () => {
  daemon.methods.set("host.info", () => ({
    id: "host-a",
    name: "laptop",
    version: "test",
    protocol: 1,
    capabilities: ["projectless_workspaces"],
  }));
  daemon.methods.set("workspace.create", () => ({
    ...workspace,
    project_id: "",
    kind: "main",
    jj: undefined,
    bookmark: undefined,
    title: "Parser spike",
  }));
  const c = client();
  await c.connect();
  await until(() => c.getLastServerInfoMessage() != null);
  expect(c.getLastServerInfoMessage()?.features?.projectlessWorkspaces).toBe(true);
  const result = await c.createWorkspace({
    source: { kind: "managed_directory" },
    title: "Parser spike",
    idempotencyKey: "managed",
  });
  expect(calls("workspace.create")[0].params).toEqual({
    isolation: "managed",
    title: "Parser spike",
    op: "managed",
  });
  expect(result.workspace?.project).toBeUndefined();
  expect(result.workspace).toMatchObject({
    projectId: null,
    projectRootPath: null,
    projectDisplayName: null,
    projectKind: null,
    workspaceKind: "directory",
  });
  expect(calls("project.open")).toHaveLength(0);
});
