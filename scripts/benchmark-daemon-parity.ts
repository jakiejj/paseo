// Linux. Run once per fresh process as in docs/qa-evidence/phase4-performance.md.
import assert from "node:assert/strict";
import { spawn, execFileSync } from "node:child_process";
import { once } from "node:events";
import { mkdtempSync, readFileSync, writeFileSync, rmSync, mkdirSync, existsSync } from "node:fs";
import { createServer, connect } from "node:net";
import { DatabaseSync } from "node:sqlite";
import { setTimeout as sleep } from "node:timers/promises";
import { WebSocket } from "ws";
import {
  DaemonClient,
  type FetchAgentTimelineCursor,
  type WebSocketLike,
} from "@getpaseo/client/internal/daemon-client";
import { PaseoClient } from "../rust/client-ts/src/client";

const mode = process.argv[2];

async function server() {
  assert(/^\/tmp\/p4-[a-zA-Z0-9]{6}$/.test(process.env.HOME ?? ""));
  assert(process.env.PASEO_HOME === process.env.HOME + "/.paseo");
  assert(Number(process.argv[3]) > 1024 && Number(process.argv[3]) !== 6767);
  const { createTestPaseoDaemon } =
    await import("../packages/server/src/server/test-utils/paseo-daemon");
  const daemon = await createTestPaseoDaemon({
    paseoHomeRoot: process.env.HOME,
    workDir: process.env.HOME + "/repo",
    listenPort: Number(process.argv[3]),
    relayEnabled: false,
  });
  process.on("SIGTERM", async () => {
    await daemon.close();
    process.exit();
  });
}
const hz = Number(execFileSync("getconf", ["CLK_TCK"]));
function usage(pid: number) {
  const root = "/proc/" + pid + "/";
  const fields = readFileSync(root + "stat", "utf8").split(" ");
  return {
    cpu: ((Number(fields[13]) + Number(fields[14])) * 1000) / hz,
    hwm: Number(readFileSync(root + "status", "utf8").match(/VmHWM:\s+(\d+)/)?.[1]),
  };
}
async function run() {
  const rs = mode === "rs";
  assert(rs || mode === "ts");
  const fake = process.env.PASEO_PARITY_FAKE_ACP;
  assert(fake?.startsWith("/"));
  const portServer = createServer().listen(0, "127.0.0.1");
  await once(portServer, "listening");
  const addr = portServer.address();
  assert(addr && typeof addr !== "string" && addr.port !== 6767);
  portServer.close();
  const listen = "127.0.0.1:" + addr.port;
  const url = "ws://" + listen + "/ws";
  const home = mkdtempSync("/tmp/p4-");
  const cwd = home + "/repo";
  mkdirSync(cwd);
  const env = {
    HOME: home,
    PATH: process.env.PATH,
    SHELL: "/bin/bash",
    PASEO_HOME: home + "/.paseo",
    PASEO_RS_HOME: home,
  };
  writeFileSync(
    home + "/config.toml",
    `[server]
listen = "${listen}"
et_listen = "off"
[agents.providers.fake]
command = ${JSON.stringify(fake)}
name = "Fake"
env = { PASEO_E2E_FAKE_ACP = "1" }
[terminals]
idle_ms = 1000
`,
  );
  const bin = process.env.PASEO_PARITY_RS_BIN ?? "paseo-rs";
  const clientStart = usage(process.pid).cpu;
  const start = performance.now();
  const child = rs
    ? spawn(bin, ["daemon", "run", "--listen", listen], { env, detached: true, stdio: "inherit" })
    : spawn(process.execPath, ["--import", "tsx", process.argv[1], "server", String(addr.port)], {
        env,
        detached: true,
        stdio: "inherit",
      });
  const done = once(child, "exit");
  let socket: WebSocket | undefined;
  const stop = (signal: NodeJS.Signals) => {
    if (child.pid && child.exitCode === null && !child.signalCode) {
      try {
        process.kill(-child.pid, signal);
      } catch (error) {
        if ((error as NodeJS.ErrnoException).code !== "ESRCH") throw error;
      }
    }
  };
  const timeout = setTimeout(() => {
    console.error("benchmark timed out");
    stop("SIGKILL");
    rmSync(home, { recursive: true, force: true });
    process.exit(1);
  }, 120000);
  try {
    assert(child.pid);
    const pid = child.pid;
    for (;;) {
      assert(child.exitCode === null && performance.now() - start < 60000, "boot failed");
      const probe = connect(addr.port, "127.0.0.1");
      try {
        await once(probe, "connect");
        probe.destroy();
        break;
      } catch {
        await sleep(5);
      }
    }
    let decodeMs = 0;
    const report = (
      op: string,
      ms: number,
      bytes: number,
      rpc: number,
      subs: number,
      dcpu: number,
      ccpu: number,
      rows?: number,
    ) => {
      const daemon = usage(pid),
        client = usage(process.pid);
      console.log(
        JSON.stringify({
          mode,
          op,
          ms,
          bytes,
          rpc,
          subs,
          rows,
          decodeMs: rs ? decodeMs : undefined,
          daemon: daemon.cpu - dcpu,
          client: client.cpu - ccpu,
          dPeak: daemon.hwm,
          cPeak: client.hwm,
        }),
      );
    };
    report("boot", performance.now() - start, 0, 0, 0, 0, clientStart);
    const token = rs
      ? JSON.parse(
          execFileSync(bin, ["--url", url, "token", "issue", "--name", "bench", "--json"], {
            env,
            encoding: "utf8",
          }),
        ).token
      : "";
    let bytes = 0,
      rpc = 0,
      subs = 0;
    function track(ws: WebSocket) {
      socket = ws;
      ws.on("message", (data) => {
        bytes += Buffer.byteLength(data as Buffer);
      });
      const send = ws.send.bind(ws);
      ws.send = (data, ...args: unknown[]) => {
        bytes += Buffer.byteLength(data as string | Uint8Array | ArrayBuffer);
        if (typeof data === "string") {
          const frame = JSON.parse(data);
          const type = frame.message?.type ?? frame.type ?? "";
          if (frame.sub || type.startsWith("subscribe_")) subs++;
          else if (frame.call || type.endsWith("_request") || type.endsWith(".request")) rpc++;
        }
        Reflect.apply(send, ws, [data, ...args]);
      };
      return ws;
    }
    let rust!: PaseoClient, ts!: DaemonClient;
    async function open() {
      if (rs) {
        const ws = track(new WebSocket(url, { headers: { Authorization: "Bearer " + token } }));
        await once(ws, "open");
        rust = new PaseoClient({
          send: (data) => ws.send(data),
          onMessage: (f) =>
            ws.on("message", (data, binary) => {
              const t = performance.now();
              f(binary ? (data as Buffer) : data.toString());
              decodeMs += performance.now() - t;
            }),
          onClose: (f) => ws.on("close", () => f()),
        });
        await rust.hello("bench");
      } else {
        ts = new DaemonClient({
          url,
          clientId: "clid_benchmark",
          clientType: "cli",
          appVersion: "0.19.2",
          webSocketFactory: (address, options) =>
            track(
              new WebSocket(address, options?.protocols, { headers: options?.headers }),
            ) as unknown as WebSocketLike,
        });
        await ts.connect();
      }
    }
    async function close() {
      if (rs) socket?.close();
      else await ts.close();
    }
    async function measure<T>(op: string, action: () => Promise<T>, settle = 0) {
      const d = usage(pid).cpu,
        c = usage(process.pid).cpu;
      bytes = rpc = subs = decodeMs = 0;
      const t = performance.now();
      const value = await action();
      const ms = performance.now() - t;
      if (settle) await sleep(settle);
      report(op, ms, bytes, rpc, subs, d, c, Array.isArray(value) ? value.length : undefined);
      return value;
    }
    await open();
    const openedWorkspace = rs
      ? (await rust.call("project.open", { path: cwd })).workspace.id
      : (await ts.openProject(cwd)).workspace?.id;
    assert(openedWorkspace);
    const workspace = openedWorkspace;
    if (!process.argv.includes("--history")) {
      await terminalCycle("cold");
      await terminalCycle("warm");
    }
    await timelines(false);
    if (process.argv.includes("--history")) await timelines(true);
    await close();

    async function terminalCycle(state: "cold" | "warm") {
      const created = Promise.withResolvers<string>();
      async function directory() {
        if (rs) {
          const [terms] = await Promise.all([
            rust.subscribe(
              "terminals",
              {},
              {
                delta: (d) => {
                  if (d.op === "upsert" && d.item.title === "Test") created.resolve(d.item.id);
                },
              },
            ),
            rust.subscribe("workspaces", {}, {}),
            rust.subscribe("attention", {}, {}),
          ]);
          return terms.snapshot?.filter((t) => t.title === "Test").map((t) => t.id);
        }
        const sub = ts.observeTerminals({ cwd });
        sub.subscribe({
          snapshot: () => {},
          update: (m) => {
            if (m.type === "terminals_changed")
              for (const t of m.payload.terminals) if (t.name === "Test") created.resolve(t.id);
          },
        });
        return (await sub.ready).terminals.filter((t) => t.name === "Test").map((t) => t.id);
      }
      assert.deepEqual(await measure(state + "-open", directory), []);
      const id: string = await measure(
        state + "-create",
        async () => {
          const command = "/bin/bash",
            args = ["--norc", "--noediting", "-i"];
          const newId = rs
            ? (await rust.call("terminal.create", { cwd, title: "Test", command, args })).id
            : (
                await ts.createTerminal(cwd, "Test", undefined, {
                  workspaceId: workspace,
                  command,
                  args,
                })
              ).terminal?.id;
          assert(newId);
          assert.equal(await created.promise, newId);
          return newId;
        },
        200,
      );
      await close();
      await open();
      assert.deepEqual(await measure(state + "-reconnect", directory), [id]);
      let receive = (data: string) => {
        void data;
      };
      await measure(state + "-attach", async () => {
        if (rs) {
          const stream = await rust.subscribe(
            "terminal.output",
            { id },
            { bytes: (b) => receive(Buffer.from(b).toString()) },
          );
          assert(stream.snapshot?.replay);
        } else {
          const ready = Promise.withResolvers<void>();
          ts.onTerminalStreamEvent((e) => {
            if (e.type === "output") receive(Buffer.from(e.data).toString());
            else if (e.replay.type === "end") ready.resolve();
          });
          await ts.subscribeTerminal(id);
          await ready.promise;
        }
      });
      async function input(data: string, accept: (chunk: string) => boolean) {
        const hit = Promise.withResolvers<void>();
        receive = (chunk) => {
          if (accept(chunk)) hit.resolve();
        };
        if (rs) await rust.call("terminal.input", { id, data });
        else ts.sendTerminalInput(id, { type: "input", data });
        await hit.promise;
      }
      for (let i = 0; i < 50; i++) {
        const key = String.fromCharCode(97 + (i % 26));
        await measure("echo", () => input(key, (x) => x.includes(key)));
      }
      await input("\x03", (x) => x.includes("C") || x.includes("$"));
      await sleep(100);
      let count = 0;
      // Generate a byte that never appears in the echoed command.
      await measure("burst", () =>
        input(`head -c 2097152 /dev/zero | tr '\\000' '\\176'\r`, (x) => {
          for (let i = 0; i < x.length; i++) if (x.charCodeAt(i) === 126) count++;
          return count >= 2097152;
        }),
      );
      assert.equal(count, 2097152);
      if (rs) await rust.call("terminal.remove", { id });
      else await ts.killTerminal(id);
      await close();
      await open();
    }
    async function timelines(matched: boolean) {
      const id = rs
        ? (await rust.call("agent.create", { workspace_id: workspace, provider: "fake" })).id
        : (
            await ts.createAgent({
              workspaceId: workspace,
              provider: "claude",
              cwd,
              title: "bench",
            })
          ).id;
      async function history(limit = 200) {
        if (rs) {
          const rows = await rust.call("agent.timeline.get", { id, limit });
          assert(Array.isArray(rows));
          return rows.map((r) => ({
            key: r.id,
            kind: r.kind,
            text: (r.data as { text?: string } | null)?.text,
          }));
        }
        return (await ts.fetchAgentTimeline(id, { direction: "tail", limit })).entries.map(
          ({ item, seqStart }) => ({
            key: seqStart,
            kind: item.type,
            text: "text" in item ? item.text : null,
          }),
        );
      }
      const prompts = Array.from(
        { length: 8 },
        (_, i) => "respond with exactly: " + i + "X".repeat(65536),
      );
      async function turn(text: string) {
        if (rs) await rust.call("agent.prompt", { id, text });
        else await ts.sendAgentMessage(id, text);
        do {
          await sleep(25);
        } while (
          (rs
            ? (await rust.call("agent.get", { id })).status
            : (await ts.fetchAgent(id))?.agent.status) !== "idle"
        );
      }
      // The real RS provider adds tool, thought, plan and turn-end rows.
      // Seed only the matched, read-only agent in this disposable home.
      const extra = Array.from({ length: 56 }, (_, i) => "short prompt " + i);
      const all = [...prompts, ...extra];
      const expected = all.flatMap((text, i) => [
        { kind: "user_message", text },
        {
          kind: "assistant_message",
          text: i < prompts.length ? text.slice("respond with exactly: ".length) : "Hello world",
        },
      ]);
      async function append(offset: number, texts: string[]) {
        if (!matched || !rs) {
          for (const text of texts) await turn(text);
          return;
        }
        const holder = home + "/agent-runtime/paseo.db";
        const db = new DatabaseSync(existsSync(holder) ? holder : home + "/paseo.db");
        try {
          db.exec("PRAGMA busy_timeout=5000; BEGIN IMMEDIATE");
          const insert = db.prepare(
            "INSERT INTO timeline_items (id,agent_id,idx,kind,data,done,created_at,rev) VALUES (?,?,?,?,?,1,?,?)",
          );
          for (let i = offset * 2; i < (offset + texts.length) * 2; i++) {
            const { kind, text } = expected[i];
            insert.run("matched-" + i, id, i, kind, JSON.stringify({ text }), Date.now(), i + 1);
          }
          db.exec("COMMIT");
        } finally {
          db.close();
        }
      }
      await append(0, prompts);
      await close();
      await open();
      for (let i = 0; i < 10; i++) {
        const rows = await measure(matched ? "matched-timeline" : "timeline", history);
        for (const text of prompts) assert(rows.some((r) => r.text === text));
        if (matched)
          assert.deepEqual(
            rows.map(({ kind, text }) => ({ kind, text })),
            expected.slice(0, 16),
          );
      }
      await append(prompts.length, extra);
      const reference = await history(1000);
      assert.equal(new Set(reference.map((row) => row.key)).size, reference.length);
      if (matched)
        assert.deepEqual(
          reference.map(({ kind, text }) => ({ kind, text })),
          expected,
        );
      await close();
      await open();
      async function pages() {
        const texts: { key: string | number; kind: string; text?: string | null }[] = [];
        const limit = 32;
        if (rs) {
          let before: number | undefined;
          while (true) {
            const page = await rust.call("agent.timeline.page", { id, limit, before });
            texts.unshift(
              ...page.items.map((item) => ({
                key: item.id,
                kind: item.kind,
                text: (item.data as { text?: string } | null)?.text,
              })),
            );
            if (!page.has_more) break;
            assert(page.items.length);
            before = page.items[0].index;
          }
        } else {
          let cursor: FetchAgentTimelineCursor | undefined;
          while (true) {
            const page = await ts.fetchAgentTimeline(id, {
              limit,
              cursor,
              direction: cursor ? "before" : "tail",
            });
            texts.unshift(
              ...page.entries.map(({ item, seqStart }) => ({
                key: seqStart,
                kind: item.type,
                text: "text" in item ? item.text : null,
              })),
            );
            if (!page.hasOlder) break;
            assert(page.startCursor);
            cursor = page.startCursor;
          }
        }
        return texts;
      }
      for (let i = 0; i < 5; i++) {
        const rows = await measure(matched ? "matched-pages" : "pages", pages);
        assert.deepEqual(rows, reference);
        if (matched) assert.equal(rpc, 4);
        const texts = rows.map((r) => r.text);
        assert.deepEqual(
          texts.filter((text) => typeof text === "string" && all.includes(text)),
          all,
        );
      }
    }
  } finally {
    socket?.terminate();
    clearTimeout(timeout);
    stop("SIGTERM");
    await Promise.race([done, sleep(3000, undefined, { ref: false })]);
    if (child.exitCode === null && !child.signalCode) {
      stop("SIGKILL");
      await done;
    }
    rmSync(home, { recursive: true, force: true });
  }
}
(mode === "server" ? server() : run()).catch((e) => {
  console.error(e);
  process.exit(1);
});
