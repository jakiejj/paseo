import type { McpToolIdentity, ToolCallDetail } from "@getpaseo/protocol/agent-types";
import { getPaseoToolLeafName } from "@getpaseo/protocol/tool-name-normalization";

/**
 * The Rust daemon names its MCP tools after its RPCs (`agent_create`) and their arguments in
 * snake_case. The app's tool catalog (labels, summaries, detail layout) knows the TypeScript
 * daemon's names, so a call is translated to the tool it stands for before it is shown.
 */

type Fields = Record<string, unknown>;

interface CatalogTool {
  /** The catalog's name. */
  tool: string;
  /** The catalog's name for `id`, in the arguments and the result. */
  id?: string;
  /** Other keys the catalog names differently, beyond camelCase. */
  keys?: Record<string, string>;
}

const CATALOG_TOOLS: Readonly<Record<string, CatalogTool>> = {
  agent_create: {
    tool: "create_agent",
    id: "agentId",
    keys: { prompt: "initialPrompt", mode: "modeId" },
  },
  agent_prompt: { tool: "send_agent_prompt", id: "agentId", keys: { text: "prompt" } },
  agent_steer: { tool: "send_agent_prompt", id: "agentId", keys: { text: "prompt" } },
  agent_subscription_add: { tool: "subscribe_agent", id: "agentId" },
  agent_subscription_remove: { tool: "unsubscribe_agent", id: "agentId" },
  agent_subscription_list: { tool: "list_agent_subscriptions" },
  agent_get: { tool: "get_agent_status", id: "agentId" },
  agent_timeline_get: { tool: "get_agent_activity", id: "agentId" },
  agent_list: { tool: "list_agents" },
  agent_rename: { tool: "update_agent", id: "agentId", keys: { title: "name" } },
  agent_cancel: { tool: "cancel_agent", id: "agentId" },
  agent_archive: { tool: "archive_agent", id: "agentId" },
  agent_permission_respond: {
    tool: "respond_to_permission",
    id: "agentId",
    keys: { option_id: "response" },
  },
  workspace_create: {
    tool: "create_workspace",
    id: "workspaceId",
    keys: { bookmark: "branchName", on: "baseBranch" },
  },
  workspace_list: { tool: "list_workspaces" },
  workspace_rename: { tool: "rename_workspace", id: "workspaceId" },
  workspace_update: { tool: "update_workspace", id: "workspaceId" },
  workspace_archive: { tool: "archive_workspace", id: "workspaceId" },
  script_list: { tool: "list_workspace_scripts" },
  script_start: { tool: "start_workspace_script", keys: { name: "scriptName" } },
  script_stop: { tool: "stop_workspace_script", keys: { name: "scriptName" } },
  terminal_create: { tool: "create_terminal", id: "terminalId", keys: { title: "name" } },
  terminal_list: { tool: "list_terminals" },
  terminal_capture: { tool: "capture_terminal", id: "terminalId" },
  terminal_input: { tool: "send_terminal_keys", id: "terminalId", keys: { data: "keys" } },
  terminal_kill: { tool: "kill_terminal", id: "terminalId" },
  schedule_create: { tool: "create_schedule" },
  schedule_update: { tool: "update_schedule" },
  schedule_list: { tool: "list_schedules" },
  schedule_inspect: { tool: "inspect_schedule" },
  schedule_run_once: { tool: "run_schedule_once" },
  schedule_pause: { tool: "pause_schedule" },
  schedule_delete: { tool: "delete_schedule" },
  heartbeat_create: { tool: "create_heartbeat" },
  heartbeat_delete: { tool: "delete_heartbeat" },
  provider_list: { tool: "list_providers" },
  host_list: { tool: "list_hosts" },
};

export interface ShownToolCall {
  name: string;
  mcp?: McpToolIdentity;
  detail: ToolCallDetail;
}

/** The call as the app's catalog knows it; any other call comes back as it is. */
export function toCatalogToolCall(call: ShownToolCall): ShownToolCall {
  const leaf = getPaseoToolLeafName(call.name, call.mcp);
  const known =
    leaf && Object.prototype.hasOwnProperty.call(CATALOG_TOOLS, leaf) ? CATALOG_TOOLS[leaf] : null;
  if (!known) return call;
  const input = call.detail.type === "unknown" && isFields(call.detail.input) && call.detail.input;
  const tool =
    leaf === "schedule_pause" && input && input.paused === false ? "resume_schedule" : known.tool;
  const server = call.mcp?.server ?? "paseo";
  return {
    name: `mcp__${server}__${tool}`,
    ...(call.mcp ? { mcp: { server, tool } } : {}),
    detail:
      call.detail.type === "unknown"
        ? {
            ...call.detail,
            input: input ? toCatalogInput(known, input) : call.detail.input,
            output: toCatalogOutput(known, call.detail.output),
          }
        : call.detail,
  };
}

function isFields(value: unknown): value is Fields {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function toCatalogInput(known: CatalogTool, input: Fields): Fields {
  const out = renameKeys({ host: "serverId", ...known.keys, ...idKey(known) }, input);
  // The catalog reads the model from `<provider>/<model>`.
  if (known.tool === "create_agent" && typeof out.provider === "string" && out.model) {
    out.provider = `${out.provider}/${String(out.model)}`;
    delete out.model;
  }
  if (isFields(out.cadence) && typeof out.cadence.expression === "string") {
    const { expression, timezone } = out.cadence;
    delete out.cadence;
    out.cron = expression;
    if (timezone) out.timezone = timezone;
  }
  return out;
}

/** The result, out of the daemon's `{output}` wrapper so that the catalog can pick its fields. */
function toCatalogOutput(known: CatalogTool, output: unknown): unknown {
  let result = isFields(output) && Object.keys(output).length === 1 ? output.output : output;
  if (typeof result === "string") result = parseFields(result);
  return isFields(result) ? renameKeys(idKey(known), result) : output;
}

function parseFields(text: string): unknown {
  try {
    return JSON.parse(text);
  } catch {
    return undefined;
  }
}

function idKey(known: CatalogTool): Record<string, string> {
  return known.id ? { id: known.id } : {};
}

function renameKeys(names: Record<string, string>, fields: Fields): Fields {
  return Object.fromEntries(
    Object.entries(fields).map(([key, value]) => [
      names[key] ?? key.replace(/_([a-z])/g, (_, letter: string) => letter.toUpperCase()),
      value,
    ]),
  );
}
