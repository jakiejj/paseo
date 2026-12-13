import {
  useCallback,
  useEffect,
  useRef,
  type Dispatch,
  type RefObject,
  type SetStateAction,
} from "react";
import { router } from "expo-router";
import type { WorkspaceProjectDescriptorPayload } from "@getpaseo/protocol/messages";
import { pickDirectory } from "@/desktop/pick-directory";
import { getOpenProjectFailureReason, registerProjectDescriptor } from "@/hooks/open-project";
import type { CloneProjectProgress } from "@/hooks/clone-project";
import { useCloneGithubProject, useOpenProject } from "@/hooks/use-open-project";
import { getHostRuntimeStore, useHostRuntimeClient } from "@/runtime/host-runtime";
import { useAddProjectFlowStore } from "@/stores/add-project-flow-store";
import { usePanelStore } from "@/stores/panel-store";
import { useSessionStore } from "@/stores/session-store";
import { selectWorkspace } from "@/stores/session-store-hooks/selectors";
import { buildHostWorkspaceRoute, buildNewWorkspaceRoute } from "@/utils/host-routes";
import {
  failAddProjectSubmission,
  progressAddProjectSubmission,
  startAddProjectSubmission,
  type AddProjectFlowState,
  type GithubRepositoryChoice,
} from "./model";

/** A failure found before any work starts, shown the same way as one the host reports. */
function rejectSubmission(state: AddProjectFlowState, message: string): AddProjectFlowState {
  return failAddProjectSubmission(startAddProjectSubmission(state), message);
}

/** Records clone progress while the submission running now is still the current one. */
function cloneProgress(
  submissionRef: RefObject<symbol | null>,
  setState: Dispatch<SetStateAction<AddProjectFlowState>>,
): (progress: CloneProjectProgress) => void {
  const submission = submissionRef.current;
  return (progress) => {
    if (submissionRef.current !== submission) return;
    setState((state) => progressAddProjectSubmission(state, progress));
  };
}

export interface AddProjectActions {
  openFolder: (path: string) => void;
  browse: () => void;
  clone: (repository: GithubRepositoryChoice, location: string) => void;
  /** Expects a name that passed `validateNewFolderName`; the New folder tab only offers those. */
  createFolder: (name: string, location: string) => void;
}

/** What a submission's work reports: the project to open, or why it failed. */
type SubmissionOutcome =
  | { ok: true; project: WorkspaceProjectDescriptorPayload; workspaceId?: string | null }
  | { ok: false; error: string };

/** How long an added project's workspace may take to reach the app before the add fails. */
const WORKSPACE_ARRIVAL_TIMEOUT_MS = 15_000;

const WORKSPACE_ARRIVAL_POLL_MS = 100;

/**
 * Resolves true once the workspace is in the session store, false after `timeoutMs`. The routed
 * host sends the workspace as its own update, after the add response.
 */
async function waitForWorkspace(
  serverId: string,
  workspaceId: string,
  timeoutMs: number,
): Promise<boolean> {
  const arrived = () => selectWorkspace(useSessionStore.getState(), serverId, workspaceId) !== null;
  const deadline = Date.now() + timeoutMs;
  while (!arrived()) {
    if (Date.now() >= deadline) return false;
    await new Promise((resolve) => setTimeout(resolve, WORKSPACE_ARRIVAL_POLL_MS));
  }
  return true;
}

/**
 * The three ways a project gets added. Each one records its progress and failure in the flow
 * state and, on success, closes the flow and opens a new workspace for the project.
 */
export function useAddProjectActions(input: {
  hostId: string | null;
  setState: Dispatch<SetStateAction<AddProjectFlowState>>;
  onClose: () => void;
}): AddProjectActions {
  const { hostId, setState, onClose } = input;
  const client = useHostRuntimeClient(hostId ?? "");
  const openProject = useOpenProject(hostId);
  const cloneGithubProject = useCloneGithubProject(hostId);
  const setHasHydratedWorkspaces = useSessionStore((store) => store.setHasHydratedWorkspaces);
  const rememberLocation = useAddProjectFlowStore((store) => store.rememberLocation);
  // The running submission, if any. It belongs to the open sheet and the host it started on:
  // closing the sheet or losing that host abandons it, so a late result neither navigates nor
  // blocks the next submission.
  const submissionRef = useRef<symbol | null>(null);
  useEffect(
    () => () => {
      submissionRef.current = null;
    },
    [hostId],
  );

  /** Runs one submission at a time and opens a new workspace for the project it adds. */
  const run = useCallback(
    async (serverId: string, work: () => Promise<SubmissionOutcome>, fallbackError: string) => {
      if (submissionRef.current) return;
      const submission = Symbol("add-project-submission");
      submissionRef.current = submission;
      const isCurrent = () => submissionRef.current === submission;
      setState(startAddProjectSubmission);
      let outcome: SubmissionOutcome;
      try {
        outcome = await work();
      } catch (error) {
        const message = error instanceof Error && error.message ? error.message : fallbackError;
        outcome = { ok: false, error: message };
      }
      if (!isCurrent()) return;
      if (!outcome.ok) {
        submissionRef.current = null;
        setState((state) => failAddProjectSubmission(state, outcome.error));
        return;
      }
      // The workspace page renders nothing until its workspace is in the store, so wait for it
      // rather than opening an empty page. The project stays added if it times out; a retry
      // reopens the same folder, which is idempotent.
      const workspaceId = outcome.workspaceId ?? null;
      if (workspaceId) {
        const arrived = await waitForWorkspace(serverId, workspaceId, WORKSPACE_ARRIVAL_TIMEOUT_MS);
        if (!isCurrent()) return;
        if (!arrived) {
          submissionRef.current = null;
          setState((state) =>
            failAddProjectSubmission(state, "Project added, but its workspace did not arrive"),
          );
          return;
        }
      }
      submissionRef.current = null;
      onClose();
      usePanelStore.getState().showMobileAgent();
      router.navigate(
        workspaceId
          ? buildHostWorkspaceRoute(serverId, workspaceId)
          : buildNewWorkspaceRoute({
              serverId,
              projectId: outcome.project.projectId,
              sourceDirectory: outcome.project.projectRootPath,
              displayName: outcome.project.projectDisplayName,
            }),
      );
    },
    [onClose, setState],
  );

  const openFolder = useCallback(
    (path: string) => {
      if (!hostId) return;
      void run(
        hostId,
        async () => {
          const result = await openProject(path);
          if (result.ok) {
            return { ok: true, project: result.project, workspaceId: result.workspaceId ?? null };
          }
          if (getOpenProjectFailureReason(result) === "directory_not_found") {
            return { ok: false, error: "Folder not found" };
          }
          return { ok: false, error: result.error ?? "Unable to add project" };
        },
        "Unable to add project",
      );
    },
    [hostId, openProject, run],
  );

  // The desktop folder dialog is modal to the window, so nothing else can start while it is open.
  const browse = useCallback(() => {
    if (!hostId || submissionRef.current) return;
    void (async () => {
      try {
        const path = await pickDirectory();
        if (path) openFolder(path);
      } catch {
        setState((state) => rejectSubmission(state, "Unable to browse for a folder"));
      }
    })();
  }, [hostId, openFolder, setState]);

  const clone = useCallback(
    (repository: GithubRepositoryChoice, location: string) => {
      if (!hostId) return;
      void run(
        hostId,
        async () => {
          const result = await cloneGithubProject(
            repository.cloneUrl,
            location,
            repository.cloneProtocol,
            cloneProgress(submissionRef, setState),
          );
          if (!result.ok) return { ok: false, error: result.error ?? "Unable to clone project" };
          rememberLocation(hostId, location);
          return { ok: true, project: result.project };
        },
        "Unable to clone project",
      );
    },
    [cloneGithubProject, hostId, rememberLocation, run, setState],
  );

  const createFolder = useCallback(
    (name: string, location: string) => {
      if (!hostId) return;
      void run(
        hostId,
        async () => {
          if (!client) return { ok: false, error: "Unable to create folder" };
          const payload = await client.createProjectDirectory({
            parentPath: location,
            name: name.trim(),
          });
          if (payload.error || !payload.project) {
            return { ok: false, error: payload.error ?? "Unable to create folder" };
          }
          registerProjectDescriptor({
            serverId: hostId,
            project: payload.project,
            upsertProject: (serverId, project) =>
              getHostRuntimeStore().acceptProjectSnapshot(serverId, project),
            setHasHydratedWorkspaces,
          });
          rememberLocation(hostId, location);
          return { ok: true, project: payload.project };
        },
        "Unable to create folder",
      );
    },
    [client, hostId, rememberLocation, run, setHasHydratedWorkspaces],
  );

  return { openFolder, browse, clone, createFolder };
}
