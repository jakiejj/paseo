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
import { z } from "zod";
import { DaemonConnectionError, DaemonRpcError } from "./errors";
import type { Methods } from "../../client-ts/src/generated/api";

type Terminal = Methods["terminal.create"]["result"];
type Command = Extract<keyof Methods, `terminal.${string}` | "project.clone.github">;

type CreateOptions = Omit<CreateTerminalRequest, "cwd" | "name" | "type" | "requestId">;
type Created = CreateTerminalResponse["payload"] & { createdTerminal?: Terminal };
type RenameInput = Pick<RenameTerminalRequest, "title" | "terminalId"> & { requestId?: string };
type CloneInput = Omit<ProjectGithubCloneRequest, "type" | "requestId">;

export interface CommandSource {
  call<M extends Command>(
    method: M,
    params: Methods[M]["params"],
    options?: { timeoutMs?: number },
  ): Promise<Methods[M]["result"]>;
}
const cloneFailure = z.object({
  cloneFailure: z.object({
    requestId: z.string(),
    repo: z.string(),
    checkoutPath: z.string().nullable(),
    project: z.null(),
    error: z.string(),
  }),
});

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export function createClientCommands(
  source: () => CommandSource,
  requestId: (given?: string) => string,
  supports: (capability: string) => boolean,
) {
  // A reconnect keeps ownership. Two clients in one app must still make separate claims.
  const resizeClientId = `app-${Math.random().toString(36).slice(2, 12)}`;
  const warned = new Set<string>();
  function optionalInput(capability: string) {
    if (supports(capability)) return true;
    if (!warned.has(capability)) {
      warned.add(capability);
      console.warn("[terminal] Update the host to enable this input.", { capability });
    }
    return false;
  }
  const update = "Update the host to manage terminal sessions.";
  return {
    async createTerminal(
      cwd: string,
      name?: string,
      given?: string,
      options: CreateOptions = {},
    ): Promise<Created> {
      const rid = requestId(given);
      if (!supports("terminal_create_cwd") || !supports("terminal_session_commands"))
        return { terminal: null, error: update, requestId: rid };
      if (options.defaultColors && !supports("terminal_palette"))
        return { terminal: null, error: "Update the host to set terminal colors.", requestId: rid };
      return source().call("terminal.session.create", {
        cwd,
        ...(name !== undefined ? { name } : {}),
        ...options,
        ...(options.defaultColors ? { client: resizeClientId } : {}),
        requestId: rid,
      });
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
          client: resizeClientId,
        });
      } else if (message.type === "palette" && optionalInput("terminal_palette")) {
        sent = host.call("terminal.palette", {
          id: terminalId,
          defaultColors: message.defaultColors,
          intent: message.intent ?? "claim",
          client: resizeClientId,
        });
      } else if (message.type === "mouse" && !warned.has("mouse")) {
        // The TS PTY ignores raw mouse events too. Encoded escape sequences use input.
        warned.add("mouse");
        console.warn("[terminal] Mouse messages are unsupported.");
      }
      sent?.catch((error: unknown) => {
        console.warn("[terminal] input failed", { terminalId, error });
      });
    },
    async killTerminal(
      terminalId: string,
      given?: string,
    ): Promise<KillTerminalResponse["payload"]> {
      if (!supports("terminal_session_commands")) throw new Error(update);
      return source().call("terminal.session.close", {
        terminalId,
        requestId: requestId(given),
      });
    },
    async renameTerminal(input: RenameInput): Promise<RenameTerminalResponse["payload"]> {
      const rid = requestId(input.requestId);
      if (!supports("terminal_session_commands"))
        return { requestId: rid, success: false, error: update };
      return source().call("terminal.session.rename", {
        ...input,
        requestId: rid,
      });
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
        return await source().call(
          "project.clone.github",
          { ...input, requestId: rid },
          { timeoutMs: 5 * 60 * 1000 },
        );
      } catch (error) {
        if (error instanceof DaemonConnectionError) throw error;
        if (error instanceof DaemonRpcError) {
          const failure = cloneFailure.safeParse(error.data);
          if (failure.success && failure.data.cloneFailure.requestId === rid)
            return failure.data.cloneFailure;
        }
        return {
          requestId: rid,
          repo: input.repo.trim().replace(/(\w+:\/\/)[^/\s]*@/g, "$1***@"),
          checkoutPath: null,
          project: null,
          error: errorMessage(error),
        };
      }
    },
  };
}
