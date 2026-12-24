import type { PlanOutcome } from "@/components/plan-card";
import type { ComponentType } from "react";
import type { ToolCallDetail, McpToolIdentity } from "@getpaseo/protocol/agent-types";
import type { ToolCallDisplayInput } from "@/utils/tool-call-display";
import { buildToolCallDisplayModel } from "@/utils/tool-call-display";
import { extractToolCallFilePath } from "@/utils/extract-tool-call-file-path";
import {
  hasMeaningfulToolCallDetail,
  isPendingToolCallDetail,
} from "@/utils/tool-call-detail-state";

type ToolCallStatus = "executing" | "running" | "completed" | "failed" | "canceled";
export type ToolCallPresentationIcon = ComponentType<{ size?: number; color?: string }>;

export interface BuildToolCallPresentationInput {
  toolName: string;
  mcp?: McpToolIdentity;
  status: ToolCallStatus;
  error: unknown;
  detail?: ToolCallDetail;
  cwd?: string;
  metadata?: Record<string, unknown>;
  targetAgentTitle?: string;
  resolveIcon: ToolCallIconResolver;
}

export interface ToolCallPresentation {
  detail: ToolCallDetail | undefined;
  displayName: string;
  summary?: string;
  errorText?: string;
  icon: ToolCallPresentationIcon;
  isLoadingDetails: boolean;
  hasDetails: boolean;
  canOpenDetails: boolean;
  openFilePath: string | null;
  isPlan: boolean;
  planOutcome?: PlanOutcome;
}

export type ToolCallIconResolver = (
  toolName: string,
  detail: ToolCallDetail | undefined,
  mcp?: McpToolIdentity,
) => ToolCallPresentationIcon;

function displayStatus(status: ToolCallStatus): ToolCallDisplayInput["status"] {
  return status === "executing" ? "running" : status;
}

function displayDetail(detail: ToolCallDetail | undefined): ToolCallDetail {
  return detail ?? { type: "unknown", input: null, output: null };
}

export function buildToolCallPresentation(
  input: BuildToolCallPresentationInput,
): ToolCallPresentation {
  const detail = input.detail;
  const detailForDisplay = displayDetail(detail);
  const displayModel = buildToolCallDisplayModel({
    name: input.toolName,
    mcp: input.mcp,
    status: displayStatus(input.status),
    error: input.error ?? null,
    detail: detailForDisplay,
    metadata: input.metadata,
    cwd: input.cwd,
    targetAgentTitle: input.targetAgentTitle,
  });
  const isLoadingDetails = isPendingToolCallDetail({
    detail,
    status: input.status,
    error: input.error,
  });
  const hasDetails = Boolean(input.error) || hasMeaningfulToolCallDetail(detail);

  return {
    detail,
    displayName: displayModel.displayName,
    summary: answeredSummary(detail) ?? displayModel.summary,
    errorText: displayModel.errorText,
    icon: input.resolveIcon(input.toolName, detail, input.mcp),
    isLoadingDetails,
    hasDetails,
    canOpenDetails: hasDetails || isLoadingDetails,
    openFilePath: extractToolCallFilePath(detail),
    isPlan: input.detail?.type === "plan",
    planOutcome: input.detail?.type === "plan" ? resolvePlanOutcome(input) : undefined,
  };
}

function hasAnswer(question: unknown): boolean {
  return (
    typeof question === "object" &&
    question !== null &&
    typeof (question as { answer?: unknown }).answer === "string"
  );
}

/**
 * The text of an answered question (each question with `→ answer`), shown in place of the call's
 * row. The daemon records the answers on the call while it is still open, and the provider reports
 * it completed later, so this does not wait for the call's status.
 */
export function answeredQuestionText(detail: ToolCallDetail | undefined): string | undefined {
  if (detail?.type !== "plain_text" || !detail.text) return undefined;
  const questions = (detail as { questions?: unknown }).questions;
  return Array.isArray(questions) && questions.some(hasAnswer) ? detail.text : undefined;
}

/** An answered question's row reads as what the user chose (the daemon's `questions[].answer`). */
function answeredSummary(detail: ToolCallDetail | undefined): string | undefined {
  const questions = (detail as { questions?: unknown } | undefined)?.questions;
  if (!Array.isArray(questions)) return undefined;
  const answers = questions
    .map((q) => (q && typeof q === "object" ? (q as { answer?: unknown }).answer : undefined))
    .filter((answer): answer is string => typeof answer === "string" && answer.length > 0);
  return answers.length > 0 ? answers.join(" · ") : undefined;
}

function resolvePlanOutcome(input: BuildToolCallPresentationInput): PlanOutcome | undefined {
  if (input.status === "canceled") return "canceled";
  if (input.metadata?.approved === false) return "rejected";
  if (input.metadata?.approved === true) return "approved";
  if (input.status === "running" || input.status === "executing") return "pending";
  return undefined;
}
