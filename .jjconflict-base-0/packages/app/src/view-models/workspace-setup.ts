// The setup panel's snapshot from the Rust daemon's `workspace.setup` topic.

import type { WorkspaceSetupSnapshot } from "@getpaseo/protocol/messages";
import type { WireWorkspace, WireWorkspaceSetup } from "@/subscriptions/wire";

/** The app's setup words: `succeeded` is `completed`. */
function setupStatus(state: WireWorkspaceSetup["status"]): "running" | "completed" | "failed" {
  if (state === "succeeded") return "completed";
  if (state === "failed") return "failed";
  return "running";
}

type SetupCommand = Extract<
  WorkspaceSetupSnapshot["detail"],
  { type: "worktree_setup" }
>["commands"][number];

function toSetupCommand(
  command: WireWorkspaceSetup["commands"][number],
  index: number,
  cwd: string,
): SetupCommand {
  const out: SetupCommand = {
    index,
    command: command.command,
    cwd,
    log: command.log,
    status: setupStatus(command.status),
    exitCode: command.exit_code ?? null,
  };
  if (command.duration_ms != null) out.durationMs = command.duration_ms;
  return out;
}

/**
 * Commands that have not started yet are left out: the panel lists a command once it runs.
 * `index` is 1-based, the command's place in the whole run.
 */
export function toSetupSnapshot(
  setup: WireWorkspaceSetup,
  workspace: WireWorkspace | undefined,
): WorkspaceSetupSnapshot {
  const cwd = workspace?.path ?? "";
  const started = setup.commands
    .map((command, i) => ({ command, index: i + 1 }))
    .filter(({ command }) => command.status !== "pending");
  return {
    status: setupStatus(setup.status),
    detail: {
      type: "worktree_setup",
      worktreePath: cwd,
      branchName: workspace?.branch ?? "",
      log: started.map(({ command }) => command.log).join(""),
      commands: started.map(({ command, index }) => toSetupCommand(command, index, cwd)),
      ...(setup.commands.some((command) => command.truncated) ? { truncated: true } : {}),
    },
    error: setup.error ?? null,
  };
}
