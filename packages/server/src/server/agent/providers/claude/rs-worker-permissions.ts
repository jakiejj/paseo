import { z } from "zod";
import type { AgentPermissionRequest, AgentPermissionResponse } from "../../agent-sdk-types.js";

const questionsSchema = z
  .array(
    z.object({
      question: z.string(),
      header: z.string().optional(),
      multiSelect: z.boolean().optional(),
      options: z.array(z.object({ label: z.string(), description: z.string().optional() })),
    }),
  )
  .min(1);

interface Request {
  method: string;
  params: Record<string, unknown>;
  answer(result: unknown): AgentPermissionResponse;
}

const deny: AgentPermissionResponse = { behavior: "deny" };

export function permissionRequest(sessionId: string, request: AgentPermissionRequest): Request {
  const toolCallId = request.metadata?.toolUseId ?? request.id;
  if (request.kind === "question") {
    const questions = questionsSchema.parse(request.input?.questions);
    const properties: Record<string, unknown> = {};
    for (const [index, q] of questions.entries()) {
      const field = "question_" + index;
      const select = {
        type: "string",
        oneOf: q.options.map((o) => ({
          const: o.label,
          title: o.label,
          description: o.description,
        })),
      };
      properties[field] = {
        title: q.header,
        description: q.question,
        ...(q.multiSelect ? { type: "array", items: select } : select),
      };
      properties[field + "_custom"] = { type: "string" };
    }
    return {
      method: "elicitation/create",
      params: {
        sessionId,
        toolCallId,
        mode: "form",
        message: request.title ?? request.name,
        requestedSchema: { type: "object", properties },
      },
      answer(result) {
        const accepted = z
          .object({
            action: z.literal("accept"),
            content: z.record(z.string(), z.union([z.string(), z.array(z.string())])),
          })
          .safeParse(result);
        if (!accepted.success) return deny;
        const { content } = accepted.data;
        const answers: Record<string, string> = {};
        for (const [index, q] of questions.entries()) {
          const field = "question_" + index;
          const answer = [content[field], content[field + "_custom"]]
            .flat()
            .filter(Boolean)
            .join(", ");
          if (answer) answers[q.question] = answer;
        }
        return Object.keys(answers).length
          ? { behavior: "allow", updatedInput: { answers } }
          : deny;
      },
    };
  }
  const actions = request.actions?.length
    ? request.actions
    : [
        { id: "allow_once", label: "Allow once", behavior: "allow" },
        { id: "reject_once", label: "Deny", behavior: "deny" },
      ];
  return {
    method: "session/request_permission",
    params: {
      sessionId,
      toolCall: {
        toolCallId,
        title: request.title ?? request.name,
        tool_name: request.name,
        rawInput: request.input,
      },
      options: actions.map((action) => ({
        optionId: action.id,
        name: action.label,
        kind: action.behavior === "allow" ? "allow_once" : "reject_once",
      })),
    },
    answer(result) {
      const choice = z
        .object({ outcome: z.object({ outcome: z.literal("selected"), optionId: z.string() }) })
        .safeParse(result);
      if (!choice.success) return deny;
      const action = actions.find((a) => a.id === choice.data.outcome.optionId);
      return action?.behavior === "allow"
        ? { behavior: "allow", selectedActionId: action.id }
        : deny;
    },
  };
}
