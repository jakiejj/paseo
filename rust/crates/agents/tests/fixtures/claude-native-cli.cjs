#!/usr/bin/env node
// A `claude` that plays one scripted case, for comparing the native Claude transport with the
// TypeScript worker. `<dir>/claude` is a wrapper that calls `play(dir)`; the case is
// `<dir>/case.jsonl`. `node claude-native-cli.cjs --normalize <dir>` prints what a run recorded.
//
// A case is JSON lines in conversation order. `rs` lines are the runtime's side, played by both
// recorders (rs-native-parity.test.ts and claude_native/parity_tests.rs):
//   {"rs":"file","path","lines"}           write a JSONL file before going on
//   {"rs":"send","id","method","params"}   an ACP request; `id` names its response
//   {"rs":"notify","method","params"}      an ACP notification
//   {"rs":"wait","for":{...}}              the next raw frame that contains this pattern, or with
//                                          an `id` that response, even when it came earlier
//   {"rs":"reply","result":{...}}          answer the request the last `wait` found
//   {"rs":"sleep","ms"}
// $SESSION, $CWD, $CONFIG (Claude's config directory) and $PROJECT (the cwd's folder in it)
// are filled in. The recorders open nothing on their own except a catalog probe beforehand, as
// the daemon does; `{"rs":"cold"}` skips it. `$REPEAT(<n>,<text>)` in their strings is the text n
// times over; a recording shows a very long string by its ends, length and hash.
//
// `cli` lines are Claude Code's side. The shapes are from Claude Code 2.1.357:
//   {"cli":"launch"}                       the script of the next process that gets a prompt
//   {"cli":"on","match","response"|"error"} answer such control requests with this, always
//   {"cli":"turn","match"}                 take a prompt and open its turn
//   {"cli":"expect","match"}               wait for a stdin message
//   {"cli":"emit","message"}               print a message as is
//   {"cli":"stream","text","thinking"}     a streamed assistant message (arrays of deltas)
//   {"cli":"say","content"}                an assistant message without deltas
//   {"cli":"tool","id","name","input"}     a streamed tool call
//   {"cli":"done","id","content"}          its result
//   {"cli":"ask","tool","input","request"} can_use_tool, then wait for the answer
//   {"cli":"result", ...fields}            end the turn; "idle":false keeps the session running
//   {"cli":"exit","code"|"signal","stderr","hold"} "hold": a child keeps stdout open this many ms
//   {"cli":"sleep","ms"}
// "parent" on say, tool, done and ask puts the message in that Agent call's child.
// $UUID is the last turn's prompt uuid and $SEEN the last expected message's. Other control requests succeed on their own.
const fs = require("node:fs");
const path = require("node:path");
const { createHash, randomUUID } = require("node:crypto");

const VERSION = "2.1.357";
const MODEL = "claude-sonnet-5-6";
// Between messages, so what the SDK handles on separate queues arrives in one order.
const GAP_MS = 15;
// The SDK hands control requests over apart from messages, so an ask waits for what came before.
const ASK_GAP_MS = 60;

const LEVELS = ["low", "medium", "high", "xhigh", "max"];
const MODELS = [
  ["default", "claude-opus-5-6", "Default (recommended)", false],
  ["opus", "claude-opus-5-6", "Opus", false],
  ["fable", "claude-fable-5-2", "Fable", true],
  ["sonnet", "claude-sonnet-5-6", "Sonnet", false],
  ["haiku", "claude-haiku-5-5", "Haiku", false],
].map(([value, resolvedModel, displayName, fast]) => ({
  value,
  resolvedModel,
  displayName,
  description: `${displayName} description`,
  supportsEffort: true,
  supportedEffortLevels: LEVELS,
  supportsAdaptiveThinking: true,
  supportsFastMode: fast || undefined,
  supportsAutoMode: true,
  supportsThinkingOff: false,
}));
const INITIALIZE = {
  commands: [
    {
      name: "compact",
      description: "Free up context by summarizing the conversation so far",
      argumentHint: "<optional custom summarization instructions>",
      builtin: true,
    },
    { name: "check-docs", description: "Check docs", argumentHint: "directory" },
  ],
  agents: [{ name: "general-purpose", description: "General agent" }],
  output_style: "default",
  available_output_styles: ["default"],
  models: MODELS,
  account: { tokenSource: "none", apiProvider: "firstParty" },
  claude_code_version: VERSION,
  current_permission_mode: "default",
  hooks_applied: true,
  mcp_servers_applied: true,
  fast_mode_state: "off",
  session_state: "idle",
};

const isObject = (value) => typeof value === "object" && value !== null;

/** Whether `value` contains `pattern`: objects by key, arrays by position. */
function contains(value, pattern) {
  if (!isObject(pattern)) return Object.is(value, pattern);
  if (!isObject(value) || Array.isArray(value) !== Array.isArray(pattern)) return false;
  return Object.entries(pattern).every(([key, part]) => contains(value[key], part));
}

const readLines = (file) =>
  fs.existsSync(file) ? fs.readFileSync(file, "utf8").split("\n").filter(Boolean) : [];

function usage(tokens = {}) {
  return {
    input_tokens: 2,
    cache_creation_input_tokens: 100,
    cache_read_input_tokens: 1000,
    output_tokens: 20,
    ...tokens,
  };
}

function play(dir) {
  const argv = process.argv.slice(2);
  if (argv.includes("--version")) {
    console.log(`${VERSION} (Claude Code)`);
    return;
  }
  // Model discovery persists nothing. It gets the handshake and no part of the script.
  const discovery = argv.includes("--no-session-persistence");
  const record = (entry) =>
    fs.appendFileSync(path.join(dir, "cli.jsonl"), `${JSON.stringify(entry)}\n`);
  const launch = discovery
    ? "discovery"
    : readLines(path.join(dir, "cli.jsonl")).filter((line) => JSON.parse(line).args).length + 1;
  const env = Object.fromEntries(
    [
      "CLAUDE_AGENT_SDK_VERSION",
      "CLAUDE_CODE_ENTRYPOINT",
      "CLAUDE_CODE_EMIT_SESSION_STATE_EVENTS",
      "CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING",
    ].map((name) => [name, process.env[name]]),
  );
  if (!discovery) record({ launch, args: argv, env });

  const flag = (name) =>
    argv.find((arg) => arg.startsWith(`${name}=`))?.slice(name.length + 1) ??
    (argv.includes(name) ? argv[argv.indexOf(name) + 1] : undefined);
  const session = flag("--resume") ?? flag("--session-id") ?? randomUUID();
  let uuid = "";
  let seen = "";
  let permissionMode = flag("--permission-mode") ?? "default";
  const fill = (step) =>
    JSON.parse(
      JSON.stringify(step)
        .replaceAll("$SESSION", session)
        .replaceAll("$CWD", process.cwd())
        .replaceAll("$UUID", uuid)
        .replaceAll("$SEEN", seen),
    );
  const sections = [[]];
  for (const line of discovery ? [] : readLines(path.join(dir, "case.jsonl"))) {
    const step = JSON.parse(line);
    if (step.cli === "launch") sections.push([]);
    else if (step.cli) sections.at(-1).push(step);
  }
  // Changing a setting can start a process that never gets a prompt, or several. So a process
  // takes the next script with its first prompt, and until then only uses its `on` lines.
  const claims = path.join(dir, "claims");
  const next = () => sections[readLines(claims).length] ?? [];
  let script;
  const claim = () => {
    if (script || discovery) return;
    script = next();
    fs.appendFileSync(claims, `${launch}\n`);
    void run();
  };

  const inbox = [];
  let wake = () => {};
  const write = (message) => process.stdout.write(`${JSON.stringify(message)}\n`);
  const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  const emit = async (message) => {
    write({ session_id: session, uuid: randomUUID(), ...message });
    await sleep(GAP_MS);
  };
  const take = async (pattern) => {
    for (;;) {
      const index = inbox.findIndex((message) => contains(message, pattern));
      if (index >= 0) return inbox.splice(index, 1)[0];
      await new Promise((resolve) => {
        wake = resolve;
      });
    }
  };

  require("node:readline")
    .createInterface({ input: process.stdin })
    .on("line", (line) => {
      const message = JSON.parse(line);
      if (!discovery) record({ launch, stdin: message });
      if (message.type === "control_request") {
        const { request, request_id } = message;
        const answer = (script ?? next())
          .filter((step) => step.cli === "on")
          .map(fill)
          .find((step) => contains(request, step.match));
        if (request.subtype === "set_permission_mode") permissionMode = request.mode;
        const defaults =
          { initialize: INITIALIZE, interrupt: { still_queued: [] } }[request.subtype] ?? {};
        write({
          type: "control_response",
          response: answer?.error
            ? { subtype: "error", request_id, error: answer.error }
            : {
                subtype: "success",
                request_id,
                response: { ...defaults, ...answer?.response },
              },
        });
      }
      inbox.push(message);
      if (message.type === "user") claim();
      wake();
    })
    .on("close", () => process.exit(0));

  const state = (value) => emit({ type: "system", subtype: "session_state_changed", state: value });
  const lifecycle = (id, value) =>
    emit({ type: "command_lifecycle", command_uuid: id, state: value });
  const event = (value, parent = null) =>
    emit({ type: "stream_event", event: value, parent_tool_use_id: parent });
  let messages = 0;
  let endMessage;
  const assistant = (id, content, step) =>
    emit({
      type: "assistant",
      message: {
        model: step.model ?? MODEL,
        id,
        type: "message",
        role: "assistant",
        content,
        stop_reason: null,
        stop_sequence: null,
        usage: usage({ output_tokens: 1, ...step.usage }),
      },
      parent_tool_use_id: step.parent ?? null,
      ...step.fields,
    });
  // Claude Code prints a whole block as its own assistant message, between its deltas and stop.
  const stream = async (blocks, step, stopReason) => {
    const id = step.message ?? `msg_${launch}_${++messages}`;
    await event({
      type: "message_start",
      message: {
        model: step.model ?? MODEL,
        id,
        type: "message",
        role: "assistant",
        content: [],
        stop_reason: null,
        stop_sequence: null,
        usage: usage({ output_tokens: 1, ...step.usage }),
      },
    });
    for (const [index, { block, deltas, whole }] of blocks.entries()) {
      await event({ type: "content_block_start", index, content_block: block });
      for (const delta of deltas) await event({ type: "content_block_delta", index, delta });
      await assistant(id, [whole], step);
      await event({ type: "content_block_stop", index });
    }
    endMessage = async () => {
      endMessage = undefined;
      await event({
        type: "message_delta",
        delta: { stop_reason: stopReason, stop_sequence: null },
        usage: usage(step.usage),
      });
      await event({ type: "message_stop" });
    };
    // Claude Code asks about a tool as soon as its block ends, before the message does.
    if (stopReason !== "tool_use") await endMessage();
  };

  const steps = {
    on: async () => {},
    sleep: ({ ms }) => sleep(ms),
    emit: ({ message }) => emit(message),
    expect: async ({ match }) => {
      const message = await take(match);
      seen = message.uuid ?? "";
    },
    turn: async ({ match }) => {
      const message = await take({ type: "user", ...match });
      uuid = message.uuid;
      await state("running");
      await lifecycle(uuid, "queued");
      await lifecycle(uuid, "started");
      await steps.init({});
      if (argv.includes("--replay-user-messages")) {
        await emit({ ...message, session_id: session, isReplay: true });
      }
    },
    init: ({ fields }) =>
      emit({
        type: "system",
        subtype: "init",
        cwd: process.cwd(),
        tools: ["Task", "Bash", "Read", "Edit", "Write"],
        mcp_servers: [],
        model: flag("--model") ?? MODEL,
        permissionMode,
        slash_commands: ["compact", "check-docs"],
        apiKeySource: "none",
        claude_code_version: VERSION,
        output_style: "default",
        agents: ["general-purpose"],
        skills: [],
        plugins: [],
        ...fields,
      }),
    stream: (step) =>
      stream(
        [
          ...(step.thinking
            ? [
                {
                  block: { type: "thinking", thinking: "", signature: "" },
                  deltas: step.thinking.map((thinking) => ({ type: "thinking_delta", thinking })),
                  whole: { type: "thinking", thinking: step.thinking.join(""), signature: "sig" },
                },
              ]
            : []),
          ...(step.text
            ? [
                {
                  block: { type: "text", text: "" },
                  deltas: step.text.map((text) => ({ type: "text_delta", text })),
                  whole: { type: "text", text: step.text.join("") },
                },
              ]
            : []),
        ],
        step,
        "end_turn",
      ),
    say: (step) => assistant(step.message ?? `msg_${launch}_${++messages}`, step.content, step),
    tool: async (step) => {
      const { id, name, input } = step;
      const block = { type: "tool_use", id, name, input };
      // A child's messages arrive whole.
      if (step.parent) return steps.say({ ...step, content: [block] });
      const json = JSON.stringify(input);
      const half = Math.ceil(json.length / 2);
      await stream(
        [
          {
            block: { ...block, input: {} },
            deltas: [json.slice(0, half), json.slice(half)].map((partial_json) => ({
              type: "input_json_delta",
              partial_json,
            })),
            whole: block,
          },
        ],
        step,
        "tool_use",
      );
    },
    done: ({ id, content, error, parent, result, fields }) =>
      emit({
        type: "user",
        message: {
          role: "user",
          content: [
            {
              tool_use_id: id,
              type: "tool_result",
              content,
              ...(error === undefined ? {} : { is_error: error }),
            },
          ],
        },
        parent_tool_use_id: parent ?? null,
        ...(result === undefined ? {} : { tool_use_result: result }),
        ...fields,
      }),
    ask: async ({ tool, input, id, request, parent, wait }) => {
      const request_id = randomUUID();
      await state("requires_action");
      await sleep(ASK_GAP_MS);
      write({
        type: "control_request",
        request_id,
        request: {
          subtype: "can_use_tool",
          tool_name: tool,
          display_name: tool,
          input,
          tool_use_id: id,
          ...(parent ? { agent_id: parent } : {}),
          ...request,
        },
      });
      if (wait === false) return;
      await take({ type: "control_response", response: { request_id } });
      await state("running");
    },
    result: async ({ cli: _cli, idle, ...fields }) => {
      await emit({
        type: "result",
        subtype: "success",
        is_error: false,
        duration_ms: 1000,
        duration_api_ms: 900,
        num_turns: 1,
        result: "",
        stop_reason: "end_turn",
        total_cost_usd: 0.01,
        usage: usage(),
        modelUsage: {
          [MODEL]: {
            inputTokens: 2,
            outputTokens: 20,
            cacheReadInputTokens: 1000,
            cacheCreationInputTokens: 100,
            webSearchRequests: 0,
            costUSD: 0.01,
            contextWindow: 200000,
            maxOutputTokens: 64000,
          },
        },
        permission_denials: [],
        ...fields,
      });
      if (uuid) await lifecycle(uuid, "completed");
      if (idle !== false) await state("idle");
    },
    exit: async ({ code, signal, stderr, hold }) => {
      if (stderr) process.stderr.write(stderr);
      if (hold) {
        const child = [process.execPath, ["-e", `setTimeout(() => {}, ${hold})`]];
        require("node:child_process")
          .spawn(...child, { stdio: ["ignore", "inherit", "ignore"], detached: true })
          .unref();
      }
      await sleep(GAP_MS);
      if (signal) process.kill(process.pid, signal);
      else process.exit(code);
    },
  };
  async function run() {
    for (const step of script) {
      if (step.cli !== "ask") await endMessage?.();
      await steps[step.cli](fill(step));
    }
    await endMessage?.();
  }
}

/**
 * What a run sent, in a form two runs share. `<dir>/frames.jsonl` has the raw frames the runtime
 * received and `<dir>/cli.jsonl` what the CLI received. This hides only:
 * - values that differ on every run: UUIDs (numbered as they appear), times, the run's directory,
 *   the Paseo home images are written to, and JSON-RPC and control request ids;
 * - what the native transport leaves out on purpose: `paseo_claude_*` shadow frames, the
 *   recovery report on open and `probed` in inventories;
 * - an inventory equal to the one before it, as the worker sends one per event, and one sent
 *   before the open response, which carries it. The runtime drops updates that early;
 * - of inventories in a row with the same tasks and subagents, all but the last. The worker
 *   probes idleness on a timer, so what it reports in between depends on scheduling;
 * - how CLI flags are spelled (`--a=b` or `--a b`) and their order.
 */
function normalize(dir) {
  const { cwd, config } = JSON.parse(fs.readFileSync(path.join(dir, "paths.json"), "utf8"));
  const read = (file) => readLines(path.join(dir, file)).map((line) => JSON.parse(line));
  const raw = read("frames.jsonl");
  const session = raw.find(({ result }) => result?.sessionId)?.result.sessionId;
  // Numbered apart on each side, so a frame that one run lacks changes no number on the other.
  const cleaner = () => {
    const uuid = numbering("uuid");
    const text = (value) =>
      value
        .replaceAll(config, "<config>")
        .replaceAll(cwd, "<cwd>")
        .replaceAll(dir, "<home>")
        // Native tests share one scratch Paseo home (timeline/images.rs), as HOME is per process.
        .replace(/file:\/\/[^\s)]*\/paseo-home-test-\d+\//g, "file://<home>/.paseo/")
        .replaceAll(cwd.replace(/[^a-zA-Z0-9]/g, "-"), "<project>")
        .replaceAll(session ?? "<session>", "<session>")
        .replace(/[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}/g, uuid);
    const clean = (value, key) => {
      if (typeof value === "string") return short(text(value));
      if (typeof value === "number" && TIMES.has(key)) return "<time>";
      if (Array.isArray(value)) return value.map((entry) => clean(entry));
      if (!isObject(value)) return value;
      return Object.fromEntries(
        Object.keys(value)
          .sort()
          .map((name) => [text(name), clean(value[name], name)]),
      );
    };
    return clean;
  };
  return [...frames(raw, cleaner()), ...received(read("cli.jsonl"), cleaner())]
    .map((entry) => `${JSON.stringify(entry)}\n`)
    .join("");
}

function short(text) {
  if (text.length <= 4096) return text;
  const hash = createHash("sha256").update(text).digest("hex").slice(0, 16);
  return `${text.slice(0, 40)}<${text.length} characters, ${hash}>${text.slice(-60)}`;
}

const TIMES = new Set(["startedAt", "created_at", "updated_at"]);

function numbering(label) {
  const seen = new Map();
  return (key) => {
    if (!seen.has(key)) seen.set(key, `<${label}-${seen.size + 1}>`);
    return seen.get(key);
  };
}

function frames(raw, clean) {
  const request = numbering("request");
  let session;
  const all = raw.flatMap(({ id, method, params, result, error }) => {
    if (method === "session/update") {
      const { sessionId, update } = params;
      if (update.sessionUpdate.startsWith("paseo_claude_")) return [];
      if (update.sessionUpdate === "paseo_background_tasks") {
        if (session === undefined) return [];
        delete update.probed;
      }
      return [clean(sessionId === session ? { update } : { update, session: sessionId })];
    }
    if (method === "$/cancel_request") return [{ withdrawn: request(params.requestId) }];
    if (method && id === undefined) return [clean({ notification: method, params })];
    if (method) return [clean({ request: request(id), method, params })];
    if (result?.sessionId) {
      session = result.sessionId;
      delete result._meta.paseo.inventory.probed;
      delete result._meta.paseo.recovery;
    }
    return [clean({ response: id, result, error })];
  });
  return settled(all);
}

/** Without the inventories that say nothing new or were replaced at once. */
function settled(all) {
  const inventory = ({ update, result }) =>
    update?.sessionUpdate === "paseo_background_tasks" ? update : result?._meta?.paseo?.inventory;
  const work = (update) => JSON.stringify([update?.tasks, update?.subagents]);
  let published;
  return all.filter((entry, index) => {
    const current = inventory(entry);
    if (!current) return true;
    const following = all[index + 1]?.update;
    if (
      entry.update &&
      following?.sessionUpdate === "paseo_background_tasks" &&
      work(following) === work(current)
    ) {
      return false;
    }
    const before = published;
    published = JSON.stringify(current);
    return !entry.update || published !== before;
  });
}

function received(raw, clean) {
  const control = numbering("control");
  return raw.map(({ launch, args, env, stdin }) => {
    if (args) return clean({ launch, args: flags(args), env });
    if (stdin.type === "control_request") {
      stdin.request_id = control(`${launch}:${stdin.request_id}`);
    }
    return clean({ launch, stdin });
  });
}

function flags(args) {
  const out = {};
  for (let index = 0; index < args.length; index += 1) {
    const [, name, inline] = /^--([^=]+)(?:=([\s\S]*))?$/.exec(args[index]) ?? [];
    if (!name) {
      out[args[index]] = true;
      continue;
    }
    let value = inline;
    if (value === undefined && index + 1 < args.length && !args[index + 1].startsWith("--")) {
      value = args[++index];
    }
    try {
      value = JSON.parse(value);
    } catch {
      // Not JSON: a plain value, or a flag without one.
    }
    out[name] = value ?? true;
  }
  return out;
}

module.exports = { contains, normalize, play };
if (require.main === module && process.argv[2] === "--normalize") {
  process.stdout.write(normalize(process.argv[3]));
}
