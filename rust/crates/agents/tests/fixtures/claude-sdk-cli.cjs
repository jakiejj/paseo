#!/usr/bin/env node
const { randomUUID } = require("node:crypto");
const rl = require("node:readline").createInterface({ input: process.stdin });
if (process.argv.includes("--version")) {
  console.log("2.1.346 (Claude Code)");
  process.exit();
}
const args = process.argv.slice(2);
if (args.includes("--no-session-persistence")) {
  // Model discovery answers once a session runs: only a catalog probe may wait for it.
  const pause = new Int32Array(new SharedArrayBuffer(4));
  for (let i = 0; i < 600 && !require("node:fs").existsSync(`${__filename}.new.snapshot`); i++) {
    Atomics.wait(pause, 0, 0, 50);
  }
}
const value = (k) =>
  args.find((arg) => arg.startsWith(k + "="))?.slice(k.length + 1) ??
  (args.includes(k) ? args[args.indexOf(k) + 1] : undefined);
const session_id = value("--resume") || value("--session-id") || randomUUID();
const send = (x) => console.log(JSON.stringify({ uuid: randomUUID(), session_id, ...x }));
const permissionId = randomUUID();
let refusedPlan = false;
rl.on("line", (s) => {
  const x = JSON.parse(s);
  if (x.type === "control_request") onControlRequest(x);
  if (x.type === "user") onUser(x);
  if (
    x.type === "control_response" &&
    x.response.request_id === permissionId &&
    x.response.response?.behavior === "allow"
  ) {
    finish();
  }
  if (refusedPlan && x.type === "control_response" && x.response.request_id === permissionId) {
    finish(x.response.response?.message);
  }
});

function onControlRequest(x) {
  // A plan whose mode this CLI refuses ("refused-plan").
  if (x.request.subtype === "set_permission_mode" && refusedPlan) {
    const error = "no such mode";
    send({
      type: "control_response",
      response: { subtype: "error", request_id: x.request_id, error },
    });
    return;
  }
  if (x.request.subtype === "initialize") {
    // Each launch's systemPrompt.snapshot: false re-renders Claude Code's recorded prompt.
    require("node:fs").appendFileSync(
      `${__filename}.${value("--resume") ? "resume" : "new"}.snapshot`,
      `${x.request.systemPromptSnapshot === false ? "rerendered" : "kept"}\n`,
    );
  }
  if (x.request.subtype === "initialize" && x.request.sdkMcpServers?.includes("paseo")) {
    require("node:fs").writeFileSync(
      `${__filename}.${value("--resume") ? "resume" : "new"}.sdk`,
      "paseo",
    );
  }
  send({
    type: "control_response",
    response: {
      subtype: "success",
      request_id: x.request_id,
      response: {
        mcp_servers_applied: true,
        commands: [],
        models: [],
        agents: [],
        account: {},
        output_style: "default",
        available_output_styles: [],
        mcpServers: [],
      },
    },
  });
}

function onUser(x) {
  send({
    type: "system",
    subtype: "init",
    cwd: process.cwd(),
    tools: [],
    mcp_servers: [],
    model: "claude-sonnet-4-6",
    permissionMode: "default",
    slash_commands: [],
    apiKeySource: "none",
    claude_code_version: "2.1.346",
    output_style: "default",
    skills: [],
    plugins: [],
  });
  if (JSON.stringify(x.message.content).includes("refused-plan")) {
    refusedPlan = true;
    send({
      type: "control_request",
      request_id: permissionId,
      request: {
        subtype: "can_use_tool",
        tool_name: "ExitPlanMode",
        input: { plan: "1. Go" },
        tool_use_id: "plan-tool",
      },
    });
    return;
  }
  if (JSON.stringify(x.message.content).includes("worker-approval")) {
    // The first process is reloaded at the approval. Run a child before that boundary.
    if (!value("--resume")) {
      send({
        type: "system",
        subtype: "task_started",
        task_id: "smoke-child",
        task_type: "local_agent",
        tool_use_id: "child-call",
        description: "Inspect",
        prompt: "Inspect",
      });
      send({
        type: "system",
        subtype: "task_updated",
        task_id: "smoke-child",
        patch: { status: "completed" },
      });
    }
    // The resumed CLI reannounces an outstanding job before it needs input.
    send({
      type: "system",
      subtype: "background_tasks_changed",
      tasks: [{ task_id: "resumed-shell", task_type: "local_bash", description: "scan" }],
    });
    send({
      type: "control_request",
      request_id: permissionId,
      request: {
        subtype: "can_use_tool",
        tool_name: "Bash",
        input: { command: "pwd" },
        tool_use_id: "test-tool",
        permission_suggestions: [],
      },
    });
    return;
  }
  const [, inventory] = /(active|empty|settled) inventory/.exec(JSON.stringify(x.message)) ?? [];
  if (inventory) {
    send({ type: "command_lifecycle", command_uuid: x.uuid, state: "started" });
    INVENTORY[inventory]().forEach(send);
    finish();
    return;
  }
  if (!value("--resume")) {
    send({
      type: "system",
      subtype: "background_tasks_changed",
      tasks: [
        { task_id: "smoke-task", task_type: "local_bash", description: "private smoke task" },
      ],
    });
  }
  send({ type: "system", subtype: "background_tasks_changed", tasks: [] });
  send({
    type: "system",
    subtype: "task_notification",
    task_id: value("--resume") ? "resumed-shell" : "smoke-task",
    status: "completed",
    output_file: "/tmp/smoke-task",
    summary: "done",
  });
  finish();
}

// Background work across three turns: running, gone from the roster, and delivered.
const INVENTORY = {
  active: () => [
    {
      type: "system",
      subtype: "task_started",
      task_id: "child-1",
      task_type: "local_agent",
      tool_use_id: "child-call",
      description: "Inspect",
      prompt: "Inspect",
    },
    {
      type: "system",
      subtype: "background_tasks_changed",
      tasks: [{ task_id: "mcp-1", task_type: "mcp_task", description: "index" }],
    },
    stopHook([{ id: "cron-1", schedule: "30 14 26 11 *", recurring: false, prompt: "check" }]),
  ],
  empty: () => [
    {
      type: "system",
      subtype: "task_updated",
      task_id: "child-1",
      patch: { status: "completed" },
    },
    { type: "system", subtype: "background_tasks_changed", tasks: [] },
    stopHook([]),
  ],
  settled: () => [
    {
      type: "system",
      subtype: "task_notification",
      task_id: "mcp-1",
      status: "completed",
      output_file: "/tmp/mcp-1",
      summary: "done",
    },
    stopHook([]),
  ],
};

function stopHook(session_crons) {
  return {
    type: "control_request",
    request_id: randomUUID(),
    request: {
      subtype: "hook_callback",
      callback_id: "hook_3",
      input: { hook_event_name: "Stop", session_crons },
    },
  };
}

function finish(text = "worker-smoke-reply") {
  const usage = {
    input_tokens: 2,
    output_tokens: 3,
    cache_creation_input_tokens: 0,
    cache_read_input_tokens: 0,
  };
  send({
    type: "assistant",
    parent_tool_use_id: null,
    message: {
      type: "message",
      id: randomUUID(),
      model: "claude-sonnet-4-6",
      role: "assistant",
      content: [{ type: "text", text }],
      stop_reason: "end_turn",
      stop_sequence: null,
      usage,
    },
  });
  send({
    type: "result",
    subtype: "success",
    is_error: false,
    duration_ms: 1,
    duration_api_ms: 1,
    num_turns: 1,
    result: text,
    stop_reason: "end_turn",
    total_cost_usd: 0.0125,
    usage,
    modelUsage: {
      "claude-sonnet-4-6": {
        inputTokens: 2,
        outputTokens: 3,
        cacheReadInputTokens: 0,
        cacheCreationInputTokens: 0,
        webSearchRequests: 0,
        costUSD: 0.0125,
        contextWindow: 200000,
        maxOutputTokens: 64000,
      },
    },
    permission_denials: [],
  });
}
