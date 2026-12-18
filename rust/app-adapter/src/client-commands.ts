import type {
  CreateTerminalRequest,
  CreateTerminalResponse,
  TerminalInput,
  KillTerminalResponse,
  RenameTerminalRequest,
  RenameTerminalResponse,
  ProjectGithubCloneRequest,
  ProjectGithubCloneResponse,
} from "@getpaseo/protocol/messages";
import type { Methods } from "../../client-ts/src/generated/api";

type Terminal = Methods["terminal.create"]["result"];
type Command = Extract<keyof Methods, `terminal.${string}` | "project.clone.github">;

type CreateOptions = Omit<CreateTerminalRequest, "cwd" | "name" | "type" | "requestId">;
type Created = CreateTerminalResponse["payload"] & { createdTerminal?: Terminal };
type RenameInput = Pick<RenameTerminalRequest, "title" | "terminalId"> & { requestId?: string };
type CloneInput = Omit<ProjectGithubCloneRequest, "type" | "requestId">;

interface Source {
  call<M extends Command>(
    method: M,
    params: Methods[M]["params"],
    options?: { timeoutMs?: number },
  ): Promise<unknown>;
}
/**
 * `client` for `terminal.resize`, stable for this app's life: an `update` resize applies only
 * while this client holds the last `claim`, so a layout change here never takes the size from
 * another device that claimed it.
 */
const RESIZE_CLIENT_ID = `app-${Math.random().toString(36).slice(2, 12)}`;

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export function createClientCommands(
  source: () => Source,
  requestId: (given?: string) => string,
  supports: (capability: "terminal_create_cwd" | "project_clone_github") => boolean,
) {
  return {
    async createTerminal(
      cwd: string,
      name?: string,
      given?: string,
      options: CreateOptions = {},
    ): Promise<Created> {
      const rid = requestId(given);
      try {
        if (!supports("terminal_create_cwd")) {
          throw new Error("Update the host to create terminals by working directory.");
        }
        const terminal = (await source().call("terminal.create", {
          cwd,
          ...(options.workspaceId ? { workspace_id: options.workspaceId } : {}),
          ...(name ? { title: name } : {}),
          ...(options.command ? { command: options.command } : {}),
          ...(options.args ? { args: options.args } : {}),
          ...options.size,
        })) as Terminal;
        return {
          createdTerminal: terminal,
          terminal: {
            id: terminal.id,
            name: terminal.script ?? terminal.title,
            title: terminal.title,
            cwd,
            workspaceId: terminal.workspace_id,
            createdAt: new Date(terminal.created_at).toISOString(),
            isScript: terminal.script != null,
            activity: null,
          },
          error: null,
          requestId: rid,
        };
      } catch (error) {
        return { terminal: null, error: errorMessage(error), requestId: rid };
      }
    },
    sendTerminalInput(terminalId: string, message: TerminalInput["message"]) {
      const host = source();
      let sent: Promise<unknown> | null = null;
      if (message.type === "input") {
        sent = host.call("terminal.input", { id: terminalId, data: message.data });
      } else if (message.type === "resize") {
        sent = host.call("terminal.resize", {
          id: terminalId,
          cols: message.cols,
          rows: message.rows,
          intent: message.intent ?? "claim",
          client: RESIZE_CLIENT_ID,
        });
      }
      sent?.catch((error: unknown) => {
        console.warn("[terminal] input failed", { terminalId, error });
      });
    },
    async killTerminal(
      terminalId: string,
      given?: string,
    ): Promise<KillTerminalResponse["payload"]> {
      // terminal.kill alone would leave the exited terminal in the directory.
      await source().call("terminal.remove", { id: terminalId });
      return { terminalId, success: true, requestId: requestId(given) };
    },
    async renameTerminal(input: RenameInput): Promise<RenameTerminalResponse["payload"]> {
      const rid = requestId(input.requestId);
      try {
        await source().call("terminal.rename", { id: input.terminalId, title: input.title.trim() });
        return { requestId: rid, success: true, error: null };
      } catch (error) {
        return { requestId: rid, success: false, error: errorMessage(error) };
      }
    },
    async cloneGithubProject(
      input: CloneInput,
      given?: string,
    ): Promise<ProjectGithubCloneResponse["payload"]> {
      const rid = requestId(given);
      try {
        if (!supports("project_clone_github")) {
          throw new Error("Update the host to clone projects.");
        }
        const result = (await source().call(
          "project.clone.github",
          { ...input, requestId: rid },
          { timeoutMs: 5 * 60 * 1000 },
        )) as Methods["project.clone.github"]["result"];
        return result;
      } catch (error) {
        return {
          requestId: rid,
          repo: input.repo.trim(),
          checkoutPath: null,
          project: null,
          error: errorMessage(error),
        };
      }
    },
  };
}
