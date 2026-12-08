import { expect, test, type Page } from "../support/fixtures";
import { gotoAppShell } from "../support/helpers/app";
import { daemonWsRoutePattern } from "../support/helpers/daemon-port";
import { parseWsJsonFrame } from "../support/helpers/ws-frames";
import {
  openNewWorkspaceComposer,
  selectWorkspaceIsolation,
} from "../support/helpers/new-workspace";
import { seedWorkspace } from "../support/helpers/seed-client";
import { openAgentRoute, seedMockAgentWorkspace } from "../support/helpers/mock-agent";
import { getServerId } from "../support/helpers/server-id";
import { projectPlacementViewKey } from "../support/helpers/project-view-key";
import {
  composerLocator,
  expectComposerVisible,
  fillComposerDraft,
  enterComposerFullscreen,
  resizeComposerViewport,
  expectComposerFullscreenControls,
} from "../support/helpers/composer";
import { waitForSidebarHydration } from "../support/helpers/workspace-ui";
import {
  seedTerminalProfiles,
  selectLaunchOption,
  terminalPromptInput,
} from "../support/helpers/new-workspace-launch";

test.use({ channel: "chromium", launchOptions: { args: ["--use-fake-device-for-media-stream"] } });

type WebSocketMessage = string | Buffer;

const TRANSCRIPT = "Keep this spoken prompt visible while creating the workspace";
const PREVIEW = "Keep this spoken prompt";
const CREATE_FAILURE = "Synthetic workspace creation failure";

function parseEnvelope(message: WebSocketMessage): {
  type?: unknown;
  message?: Record<string, unknown>;
} | null {
  return parseWsJsonFrame<{ type?: unknown; message?: Record<string, unknown> }>(message);
}

function sessionMessage(message: WebSocketMessage): Record<string, unknown> | null {
  const envelope = parseEnvelope(message);
  return envelope?.type === "session" && envelope.message ? envelope.message : null;
}

function sendSessionMessage(
  ws: { send(message: string): void },
  message: Record<string, unknown>,
): void {
  ws.send(JSON.stringify({ type: "session", message }));
}

function enableDictationCapability(message: WebSocketMessage): WebSocketMessage {
  const envelope = parseEnvelope(message);
  const payload = envelope?.message?.payload;
  if (
    envelope?.message?.type !== "status" ||
    !payload ||
    typeof payload !== "object" ||
    (payload as { status?: unknown }).status !== "server_info"
  ) {
    return message;
  }

  (payload as Record<string, unknown>).capabilities = {
    voice: {
      dictation: { enabled: true, reason: "" },
      voice: { enabled: false, reason: "Realtime voice is disabled in this test." },
    },
  };
  return JSON.stringify(envelope);
}

async function installSyntheticMicrophone(page: Page): Promise<void> {
  await page.addInitScript(() => {
    const mediaDevices = navigator.mediaDevices;
    Object.defineProperty(mediaDevices, "getUserMedia", {
      configurable: true,
      value: async () => {
        const context = new AudioContext();
        const oscillator = context.createOscillator();
        const destination = context.createMediaStreamDestination();
        oscillator.connect(destination);
        oscillator.start();
        return destination.stream;
      },
    });
  });
}

async function installDictationFailureHarness(page: Page, options?: { offerSideChat?: boolean }) {
  let resolveAudioChunk!: () => void;
  let resolveCreateRequest!: () => void;
  const audioChunk = new Promise<void>((resolve) => {
    resolveAudioChunk = resolve;
  });
  const createRequest = new Promise<void>((resolve) => {
    resolveCreateRequest = resolve;
  });
  let failCreate: (() => void) | null = null;

  await page.routeWebSocket(daemonWsRoutePattern(), (ws) => {
    const server = ws.connectToServer();

    ws.onMessage((message) => {
      const request = sessionMessage(message);
      const type = request?.type;
      const dictationId = typeof request?.dictationId === "string" ? request.dictationId : null;

      if (type === "dictation_stream_start" && dictationId) {
        sendSessionMessage(ws, {
          type: "dictation_stream_ack",
          payload: { dictationId, ackSeq: -1 },
        });
        return;
      }
      if (type === "dictation_stream_chunk" && dictationId) {
        const seq = typeof request?.seq === "number" ? request.seq : 0;
        sendSessionMessage(ws, {
          type: "dictation_stream_ack",
          payload: { dictationId, ackSeq: seq },
        });
        if (seq === 0) {
          sendSessionMessage(ws, {
            type: "dictation_stream_partial",
            payload: { dictationId, text: PREVIEW, previewOnly: true },
          });
        }
        resolveAudioChunk();
        return;
      }
      if (type === "dictation_stream_finish" && dictationId) {
        sendSessionMessage(ws, {
          type: "dictation_stream_finish_accepted",
          payload: { dictationId, timeoutMs: 5_000 },
        });
        sendSessionMessage(ws, {
          type: "dictation_stream_final",
          payload: { dictationId, text: TRANSCRIPT },
        });
        return;
      }
      if (request && type === "workspace.create.request" && typeof request.requestId === "string") {
        const requestId = request.requestId;
        failCreate = () => {
          sendSessionMessage(ws, {
            type: "workspace.create.response",
            payload: {
              requestId,
              workspace: null,
              setupTerminalId: null,
              error: CREATE_FAILURE,
            },
          });
        };
        resolveCreateRequest();
        return;
      }

      server.send(message);
    });

    server.onMessage((message) => {
      const envelope = options?.offerSideChat ? parseEnvelope(message) : null;
      const payload = envelope?.message?.payload;
      if (
        envelope?.message?.type === "list_commands_response" &&
        payload &&
        typeof payload === "object"
      ) {
        envelope.message.payload = {
          ...payload,
          commands: [
            { name: "btw", description: "Ask a side question", argumentHint: "<question>" },
          ],
          error: null,
        };
        ws.send(JSON.stringify(envelope));
        return;
      }
      ws.send(enableDictationCapability(message));
    });
  });

  return {
    waitForAudio: () => audioChunk,
    waitForCreateRequest: () => createRequest,
    failWorkspaceCreation: () => {
      if (!failCreate) {
        throw new Error("Workspace creation request has not been received");
      }
      failCreate();
    },
  };
}

async function expectRecordingControlsOnToolbar(page: Page) {
  const editor = composerLocator(page);
  const controls = page.getByTestId("dictation-recording-controls");
  const send = page.getByRole("button", { name: "Insert transcription and send", exact: true });
  await expect(editor).toBeVisible();
  await expect(controls).toBeVisible();
  await expect(controls).toHaveCSS("background-color", /^rgb\(/);
  await expect(send).toBeVisible();

  const editorBox = (await editor.boundingBox())!;
  const controlsBox = (await controls.boundingBox())!;
  const sendBox = (await send.boundingBox())!;
  expect(controlsBox.y).toBeGreaterThanOrEqual(editorBox.y + editorBox.height);
  expect(controlsBox.y + controlsBox.height / 2).toBeCloseTo(sendBox.y + sendBox.height / 2, 0);
  expect(controlsBox.x + controlsBox.width).toBeLessThan(sendBox.x);
  return { controls, send };
}

test.describe("New Workspace dictation submit", () => {
  test.describe.configure({ timeout: 240_000 });

  test("keeps the spoken prompt visible while pending and after failure", async ({ page }) => {
    const seeded = await seedWorkspace({ repoPrefix: "dictation-submit-" });
    await installSyntheticMicrophone(page);
    const harness = await installDictationFailureHarness(page);

    try {
      await gotoAppShell(page);
      await waitForSidebarHydration(page);
      await openNewWorkspaceComposer(page, {
        ...seeded,
        projectViewKey: projectPlacementViewKey(getServerId(), seeded.projectId),
      });
      await selectWorkspaceIsolation(page, "local");

      const composer = composerLocator(page);
      const mic = page.getByRole("button", { name: "Start dictation", exact: true });
      const editorBox = await composer.boundingBox();
      const micBox = await mic.boundingBox();
      await mic.click();
      await harness.waitForAudio();
      await expect(composer).toHaveValue(PREVIEW);
      const { send } = await expectRecordingControlsOnToolbar(page);
      expect(await composer.boundingBox()).toEqual(editorBox);
      expect(await send.boundingBox()).toEqual(micBox);
      await send.click();
      await harness.waitForCreateRequest();
      await expect(composer).toHaveValue(TRANSCRIPT);
      await expect(composer).not.toBeEditable();

      harness.failWorkspaceCreation();

      await expect(composer).toBeEditable();
      await expect(composer).toHaveValue(TRANSCRIPT);
      await expect(page.getByText(CREATE_FAILURE).first()).toBeVisible();
    } finally {
      await seeded.cleanup();
    }
  });
});

async function startDictationWithShortcut(page: Page): Promise<void> {
  await composerLocator(page).press("Control+d");
}

test("dictating a slash command argument dismisses suggestions and keeps the command", async ({
  page,
}) => {
  const agent = await seedMockAgentWorkspace({
    repoPrefix: "side-question-dictation-",
    title: "Dictate a side question",
  });
  await installSyntheticMicrophone(page);
  const harness = await installDictationFailureHarness(page, { offerSideChat: true });
  try {
    await openAgentRoute(page, agent);
    await expectComposerVisible(page);
    await fillComposerDraft(page, "/btw");
    const suggestions = page.getByTestId("composer-autocomplete-popover");
    await expect(suggestions.getByText("/btw", { exact: true })).toBeVisible();

    await page.getByRole("button", { name: "Start dictation", exact: true }).click();
    await harness.waitForAudio();
    await expect(suggestions).toHaveCount(0);
    await page.getByRole("button", { name: "Insert transcription", exact: true }).click();
    await expect(composerLocator(page)).toHaveValue(`/btw ${TRANSCRIPT}`);
    await expect(suggestions).toHaveCount(0);
  } finally {
    await agent.cleanup();
  }
});

test("dictation previews in the existing fullscreen editor", async ({ page }) => {
  const agent = await seedMockAgentWorkspace({
    repoPrefix: "fullscreen-dictation-",
    title: "Fullscreen dictation shortcut",
  });
  await installSyntheticMicrophone(page);
  const harness = await installDictationFailureHarness(page);
  const draft = "First line\nSecond line\nThird line";
  try {
    await resizeComposerViewport(page, "portrait");
    await openAgentRoute(page, agent);
    await expectComposerVisible(page);
    await fillComposerDraft(page, draft);
    await enterComposerFullscreen(page);
    const input = composerLocator(page);
    const compactEditorBox = await input.boundingBox();
    await startDictationWithShortcut(page);
    await harness.waitForAudio();
    await expect(input).toHaveValue(`${draft} ${PREVIEW}`);
    const { controls: compactControls } = await expectRecordingControlsOnToolbar(page);
    expect(await input.boundingBox()).toEqual(compactEditorBox);
    await compactControls.getByRole("button", { name: "Cancel dictation", exact: true }).click();
    await expect(compactControls).toHaveCount(0);
    await expect(input).toHaveValue(draft);

    await resizeComposerViewport(page, "landscape");
    await expectComposerFullscreenControls(page);
    const editorBox = await input.boundingBox();
    await startDictationWithShortcut(page);
    await harness.waitForAudio();
    await expect(input).toHaveValue(`${draft} ${PREVIEW}`);
    const { controls } = await expectRecordingControlsOnToolbar(page);
    expect(await input.boundingBox()).toEqual(editorBox);
    await expect(page.getByRole("button", { name: "Exit fullscreen", exact: true })).toBeVisible();
    await expect(
      controls.getByRole("button", { name: "Insert transcription", exact: true }),
    ).toBeVisible();
    await expect(
      controls.getByRole("button", { name: "Insert transcription and send" }),
    ).toHaveCount(0);
    await controls.getByRole("button", { name: "Cancel dictation", exact: true }).click();
    await expect(controls).toHaveCount(0);
    await expect(composerLocator(page)).toBeEditable();
    await expect(composerLocator(page)).toHaveValue(draft);
    await composerLocator(page).press("Control+Shift+d");
    await expect(page.getByRole("button", { name: "Exit fullscreen", exact: true })).toHaveCount(0);
    await expect(
      page.getByText("Realtime voice is disabled in this test.", { exact: true }),
    ).toBeVisible();
    await expect(composerLocator(page)).toHaveValue(draft);
  } finally {
    await agent.cleanup();
  }
});

async function controlMicrophonePermission(page: Page) {
  const cdp = await page.context().newCDPSession(page);
  const { targetInfo } = await cdp.send("Target.getTargetInfo");
  const origin = new URL(page.url()).origin;
  return async (setting: "denied" | "granted") => {
    await cdp.send("Browser.setPermission", {
      permission: { name: "microphone" },
      setting,
      origin,
      browserContextId: targetInfo.browserContextId,
    });
  };
}

function startDictationByMic(page: Page) {
  return page.getByRole("button", { name: "Start dictation", exact: true }).click();
}

function expectDictationPermissionError(page: Page) {
  return expect(page.getByTestId("message-input-root").getByRole("alert")).toHaveText(
    "Allow microphone access and try again.",
  );
}

test("keeps the draft and retries from the mic after access is restored", async ({ page }) => {
  const agent = await seedMockAgentWorkspace({
    repoPrefix: "dictation-permission-",
    title: "Dictation permission",
  });
  const draft = "Keep my draft";
  await installDictationFailureHarness(page);
  try {
    await openAgentRoute(page, agent);
    await expectComposerVisible(page);
    await fillComposerDraft(page, draft);

    const setMicrophonePermission = await controlMicrophonePermission(page);
    await setMicrophonePermission("denied");
    await startDictationByMic(page);
    await expectDictationPermissionError(page);
    await expect(composerLocator(page)).toHaveValue(draft);

    await setMicrophonePermission("granted");
    await startDictationByMic(page);
    await expect(page.getByRole("button", { name: "Cancel dictation", exact: true })).toBeVisible();
    await expect(page.getByText("Allow microphone access and try again.")).toHaveCount(0);
    await page.getByRole("button", { name: "Cancel dictation", exact: true }).click();
    await expect(composerLocator(page)).toHaveValue(draft);
  } finally {
    await agent.cleanup();
  }
});

test("shows dictation failure when the terminal prompt starts it by shortcut", async ({ page }) => {
  const workspace = await seedWorkspace({ repoPrefix: "terminal-dictation-permission-" });
  const profile = {
    id: "echo-prompt",
    name: "Echo prompt",
    command: "echo",
    args: ["{{{prompt}}}"],
  };
  const profiles = await seedTerminalProfiles([profile]);
  await installDictationFailureHarness(page);
  try {
    await gotoAppShell(page);
    await waitForSidebarHydration(page);
    await openNewWorkspaceComposer(page, {
      ...workspace,
      projectViewKey: projectPlacementViewKey(getServerId(), workspace.projectId),
    });
    await selectLaunchOption(page, profile.id);

    const setMicrophonePermission = await controlMicrophonePermission(page);
    await setMicrophonePermission("denied");
    await terminalPromptInput(page).press("Control+d");
    await expectDictationPermissionError(page);
  } finally {
    await profiles.restore();
    await workspace.cleanup();
  }
});
