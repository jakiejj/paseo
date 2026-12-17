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
import type { Terminal, Project } from "./wire";
import { resolveRustFileTarget } from "./file-target";

type CreateOptions = Omit<CreateTerminalRequest, "cwd" | "name" | "type" | "requestId">;
type Created = CreateTerminalResponse["payload"] & { createdTerminal?: Terminal };
type RenameInput = Pick<RenameTerminalRequest, "title" | "terminalId"> & { requestId?: string };
type CloneInput = Omit<ProjectGithubCloneRequest, "type" | "requestId">;

interface Source {
  call(method: string, params: unknown, options?: { timeoutMs?: number }): Promise<unknown>;
}
/**
 * `client` for `terminal.resize`, stable for this app's life: an `update` resize applies only
 * while this client holds the last `claim`, so a layout change here never takes the size from
 * another device that claimed it.
 */
const RESIZE_CLIENT_ID = `app-${Math.random().toString(36).slice(2, 12)}`;

/** `owner/repo` becomes a GitHub URL; a URL or scp-style address passes through. */
export function cloneUrl(repo: string, protocol: "https" | "ssh" | undefined): string {
  if (/^[\w.-]+\/[\w.-]+$/.test(repo)) {
    const path = repo.replace(/\.git$/, "");
    return protocol === "ssh" ? `git@github.com:${path}.git` : `https://github.com/${path}.git`;
  }
  return repo;
}

export function repoName(repo: string): string {
  return (
    repo
      .replace(/[\\/]+$/, "")
      .split(/[/:]/)
      .pop()
      ?.replace(/\.git$/, "") ?? repo
  );
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export function createClientCommands(source: () => Source, requestId: (given?: string) => string) {
  return {
    async createTerminal(
      cwd: string,
      name?: string,
      given?: string,
      options: CreateOptions = {},
    ): Promise<Created> {
      const rid = requestId(given);
      try {
        const host = source();
        const workspaceId =
          options.workspaceId || (await resolveRustFileTarget(host, { cwd, path: "" })).workspaceId;
        const terminal = (await host.call("terminal.create", {
          workspace_id: workspaceId,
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
      const repo = input.repo.trim();
      try {
        const parent = input.targetDirectory.trim().replace(/[\\/]+$/, "");
        const { project } = (await source().call(
          "project.clone",
          {
            url: cloneUrl(repo, input.cloneProtocol),
            ...(parent ? { dir: `${parent}/${repoName(repo)}` } : {}),
            clone_id: rid,
          },
          { timeoutMs: 5 * 60 * 1000 },
        )) as { project: Project & { root_commit?: string; git?: boolean } };
        return {
          requestId: rid,
          repo,
          checkoutPath: project.path,
          project: {
            projectId: project.id,
            projectKey: project.root_commit
              ? `root:${project.root_commit}`
              : (project.key ?? project.id),
            projectDisplayName: project.name || repoName(project.path),
            projectRootPath: project.path,
            projectKind: project.jj !== undefined || project.git === true ? "git" : "directory",
          },
          error: null,
        };
      } catch (error) {
        return {
          requestId: rid,
          repo,
          checkoutPath: null,
          project: null,
          error: errorMessage(error),
        };
      }
    },
  };
}
