import type { ToolCallDetail } from "@getpaseo/protocol/agent-types";
import { describe, expect, it } from "vitest";

import {
  answeredQuestionText,
  buildToolCallPresentation,
  type ToolCallPresentationIcon,
} from "./presentation";

const fakeIcons = {
  bot: (() => null) as ToolCallPresentationIcon,
  brain: (() => null) as ToolCallPresentationIcon,
  eye: (() => null) as ToolCallPresentationIcon,
  wrench: (() => null) as ToolCallPresentationIcon,
};

function fakeResolveIcon(
  toolName: string,
  detail: ToolCallDetail | undefined,
): ToolCallPresentationIcon {
  if (detail?.type === "plain_text" && detail.icon === "bot") {
    return fakeIcons.bot;
  }
  if (detail?.type === "plan") {
    return fakeIcons.brain;
  }
  if (detail?.type === "read") {
    return fakeIcons.eye;
  }
  if (toolName === "exec_command") {
    return fakeIcons.wrench;
  }
  return fakeIcons.wrench;
}

describe("tool-call presentation", () => {
  it("summarizes an answered question by its answers", () => {
    const detail = {
      type: "plain_text",
      label: "Asking for your input",
      text: "Layout?\n→ Favorites\n\nRecent?\n→ configurable, 24h by default",
      questions: [
        { question: "Layout?", answer: "Favorites" },
        { question: "Recent?", answer: "configurable, 24h by default" },
        { question: "Skipped?" },
      ],
    } as ToolCallDetail;
    const answered = buildToolCallPresentation({
      toolName: "AskUserQuestion",
      status: "completed",
      error: null,
      detail,
      resolveIcon: fakeResolveIcon,
    });
    expect(answered.summary).toBe("Favorites · configurable, 24h by default");

    const unanswered = buildToolCallPresentation({
      toolName: "AskUserQuestion",
      status: "running",
      error: null,
      detail: {
        type: "plain_text",
        label: "Asking for your input",
        questions: [{ question: "Layout?" }],
      } as ToolCallDetail,
      resolveIcon: fakeResolveIcon,
    });
    expect(unanswered.summary).toBe("Asking for your input");
  });

  it("shows an answered question as soon as its answers are recorded, before the call ends", () => {
    // The daemon records the answers on the asking call (agent.permission.respond) while the call
    // is still open; the provider reports it completed later. Shape from a real Claude agent.
    const question =
      "FR-034's demo cases fail because the sample app's login cookie lasts 10 minutes. How should we fix it?";
    const answered = {
      type: "plain_text",
      icon: "wrench",
      label: "Asking for your input",
      text: `${question}\n→ Run demo before showcase (Recommended)`,
      questions: [
        {
          question,
          header: "Session fix",
          multiSelect: false,
          options: [{ label: "Run demo before showcase (Recommended)" }, { label: "More workers" }],
          answer: "Run demo before showcase (Recommended)",
        },
      ],
    } as ToolCallDetail;
    expect(answeredQuestionText(answered)).toBe(
      `${question}\n→ Run demo before showcase (Recommended)`,
    );

    const unanswered = {
      type: "plain_text",
      label: "Asking for your input",
      text: `${question}\n- Run demo before showcase (Recommended)`,
      questions: [{ question, header: "Session fix", options: [] }],
    } as ToolCallDetail;
    expect(answeredQuestionText(unanswered)).toBeUndefined();
    expect(answeredQuestionText({ type: "plain_text", text: "no questions" })).toBeUndefined();
  });

  it("builds badge, detail, icon, and file-open policy in one model", () => {
    const presentation = buildToolCallPresentation({
      toolName: "read_file",
      status: "completed",
      error: null,
      cwd: "/tmp/repo",
      detail: {
        type: "read",
        filePath: "/tmp/repo/src/index.ts",
        content: "console.log('hi');",
      },
      resolveIcon: fakeResolveIcon,
    });

    expect(presentation).toMatchObject({
      displayName: "Read",
      summary: "src/index.ts",
      icon: fakeIcons.eye,
      isLoadingDetails: false,
      hasDetails: true,
      canOpenDetails: true,
      openFilePath: "/tmp/repo/src/index.ts",
      isPlan: false,
    });
  });

  it("shows a shell call awaiting its command as Shell, loading its details", () => {
    const presentation = buildToolCallPresentation({
      toolName: "Bash",
      status: "running",
      error: null,
      detail: { type: "shell", command: "" },
      resolveIcon: fakeResolveIcon,
    });

    expect(presentation).toMatchObject({
      displayName: "Shell",
      summary: undefined,
      isLoadingDetails: true,
      hasDetails: false,
      canOpenDetails: true,
    });
  });

  it("marks running calls without meaningful detail as loading details", () => {
    const presentation = buildToolCallPresentation({
      toolName: "exec_command",
      status: "running",
      error: null,
      detail: {
        type: "unknown",
        input: {},
        output: null,
      },
      resolveIcon: fakeResolveIcon,
    });

    expect(presentation).toMatchObject({
      displayName: "Exec command",
      icon: fakeIcons.wrench,
      isLoadingDetails: true,
      hasDetails: false,
      canOpenDetails: true,
      openFilePath: null,
      isPlan: false,
    });
  });

  it("keeps plan calls out of the expandable badge path", () => {
    const presentation = buildToolCallPresentation({
      toolName: "ExitPlanMode",
      status: "completed",
      error: null,
      detail: {
        type: "plan",
        text: "1. Do the thing",
      },
      resolveIcon: fakeResolveIcon,
    });

    expect(presentation.isPlan).toBe(true);
    expect(presentation.icon).toBe(fakeIcons.brain);
  });
});

it.each([
  ["agent_finished", "Agent finished"],
  ["agent_errored", "Agent errored"],
  ["agent_needs_permission", "Agent needs permission"],
  ["agent_closed", "Agent closed"],
] as const)("presents the %s notification from its plain-text detail", (toolName, heading) => {
  const detail = {
    type: "plain_text" as const,
    label: "QA messenger",
    text: "The delivered notification.",
    icon: "bot" as const,
  };
  const presentation = buildToolCallPresentation({
    toolName,
    status: "completed",
    error: null,
    detail,
    resolveIcon: fakeResolveIcon,
  });
  expect(presentation.displayName).toBe(heading);
  expect(presentation.summary).toBe("QA messenger");
  expect(presentation.icon).toBe(fakeIcons.bot);
  expect(presentation.detail).toEqual(detail);
  expect(presentation.canOpenDetails).toBe(true);
});

it("shows the target agent title as context for Paseo agent tools", () => {
  const presentation = buildToolCallPresentation({
    toolName: "mcp__paseo__kill_agent",
    status: "completed",
    error: null,
    detail: { type: "unknown", input: { agentId: "agt_1" }, output: null },
    targetAgentTitle: "Reviewer",
    resolveIcon: fakeResolveIcon,
  });
  expect(presentation.displayName).toBe("Kill agent");
  expect(presentation.summary).toBe("Reviewer");
});

it("labels an MCP call from its identity, not the provider's spelling", () => {
  const presentation = buildToolCallPresentation({
    toolName: "mcp_test_mcp_echo_ping",
    mcp: { server: "test_mcp", tool: "echo_ping" },
    status: "completed",
    error: null,
    resolveIcon: fakeResolveIcon,
  });
  expect(presentation.displayName).toBe("test_mcp.echo_ping");
});
