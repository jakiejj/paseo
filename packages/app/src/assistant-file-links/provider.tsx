import {
  createContext,
  useCallback,
  useContext,
  useMemo,
  useRef,
  type MutableRefObject,
  type ReactNode,
} from "react";
import React from "react";
import type { ToastApi } from "@/components/toast-host";
import type { OpenFileDisposition } from "@/workspace/file-open";
import type { InlinePathTarget } from "./parse";
import type { AssistantFileLinkContext, GetDirectorySuggestions } from "./resolver";
import { getHostDirectorySuggestions } from "@/host-files/directory-suggestions";

export interface AssistantFileLinkDaemonClient {
  readFileConditional?: import("@getpaseo/client/internal/daemon-client").DaemonClient["readFileConditional"];
  // FORK(rs-file-reads): the Rust adapter client has `readFile` only; host-files reads over its
  // source and never calls either method.
  readFile?: import("@getpaseo/client/internal/daemon-client").DaemonClient["readFile"];
  getDirectorySuggestions: import("@getpaseo/client/internal/daemon-client").DaemonClient["getDirectorySuggestions"];
  /** Without it, a link to a folder is taken for a file. */
  listDirectory?: import("@getpaseo/client/internal/daemon-client").DaemonClient["listDirectory"];
}

/**
 * The client itself, so host-files reaches its connection, when it can read files. The Rust
 * adapter reads without `readFileConditional` (host-files/operations.rust.ts).
 */
export function canReadFiles(
  client: AssistantFileLinkDaemonClient,
): client is AssistantFileLinkDaemonClient &
  Pick<
    import("@getpaseo/client/internal/daemon-client").DaemonClient,
    "readFile" | "readFileConditional"
  > {
  return typeof client.readFileConditional === "function" || typeof client.readFile === "function";
}

/** The client itself, so host-files reaches its connection, when it can list folders. */
export function canListDirectories(
  client: AssistantFileLinkDaemonClient,
): client is AssistantFileLinkDaemonClient &
  Pick<import("@getpaseo/client/internal/daemon-client").DaemonClient, "listDirectory"> {
  return typeof client.listDirectory === "function";
}

export interface AssistantFileLinkResolverConfig {
  client?: AssistantFileLinkDaemonClient | null;
  serverId?: string;
  /** The workspace the Markdown belongs to, for actions that change its panes. */
  workspaceId?: string;
  workspaceRoot?: string;
  relativePathBase?: string;
  onOpenWorkspaceFile?: (target: InlinePathTarget, disposition: OpenFileDisposition) => void;
  onOpenBrowserUrl?: (url: string) => void;
  toast?: ToastApi | null;
}

export interface AssistantFileLinkResolverProviderProps extends AssistantFileLinkResolverConfig {
  children: ReactNode;
}

export interface AssistantFileLinkResolverContextValue {
  configRef: MutableRefObject<AssistantFileLinkResolverConfig>;
  getDirectorySuggestions: GetDirectorySuggestions;
}

const AssistantFileLinkResolverContext =
  createContext<AssistantFileLinkResolverContextValue | null>(null);

export function useAssistantFileLinkEnvironmentBridge() {
  const value = useContext(AssistantFileLinkResolverContext);
  return useCallback(
    (children: ReactNode) => (
      <AssistantFileLinkResolverContext.Provider value={value}>
        {children}
      </AssistantFileLinkResolverContext.Provider>
    ),
    [value],
  );
}

export function AssistantFileLinkResolverProvider({
  client,
  serverId,
  workspaceId,
  workspaceRoot,
  relativePathBase,
  onOpenWorkspaceFile,
  onOpenBrowserUrl,
  toast,
  children,
}: AssistantFileLinkResolverProviderProps) {
  const configRef = useRef<AssistantFileLinkResolverConfig>({
    client,
    serverId,
    workspaceId,
    workspaceRoot,
    relativePathBase,
    onOpenWorkspaceFile,
    onOpenBrowserUrl,
    toast,
  });
  configRef.current = {
    client,
    serverId,
    workspaceId,
    workspaceRoot,
    relativePathBase,
    onOpenWorkspaceFile,
    onOpenBrowserUrl,
    toast,
  };

  const getDirectorySuggestions = useCallback<GetDirectorySuggestions>(async (input) => {
    const activeClient = configRef.current.client;
    if (!activeClient) {
      return { entries: [], error: null };
    }

    const result = await getHostDirectorySuggestions(activeClient, input);
    return { entries: result.entries, error: result.error };
  }, []);

  const value = useMemo<AssistantFileLinkResolverContextValue>(
    () => ({ configRef, getDirectorySuggestions }),
    [getDirectorySuggestions],
  );

  return (
    <AssistantFileLinkResolverContext.Provider value={value}>
      {children}
    </AssistantFileLinkResolverContext.Provider>
  );
}

export function useAssistantFileLinkResolverContext(): AssistantFileLinkResolverContextValue {
  const context = useContext(AssistantFileLinkResolverContext);
  return context ?? EMPTY_CONTEXT;
}

export type { AssistantFileLinkContext };

const EMPTY_CONTEXT: AssistantFileLinkResolverContextValue = {
  configRef: { current: {} },
  getDirectorySuggestions: async () => ({ entries: [], error: null }),
};

export function useAssistantFileLinkEnvironment() {
  return useAssistantFileLinkResolverContext().configRef.current;
}
