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

const policyRefusal = z.object({
  _meta: z.object({ paseo: z.object({ denyMessage: z.string().min(1) }) }),
});

function refusal(result: unknown): AgentPermissionResponse {
  const parsed = policyRefusal.safeParse(result);
  return parsed.success
    ? { behavior: "deny", message: parsed.data._meta.paseo.denyMessage }
    : { behavior: "deny" };
}

const bashGrant = z.strictObject({
  type: z.literal("addRules"),
  behavior: z.literal("allow"),
  destination: z.enum(["localSettings", "session"]),
  rules: z.tuple([z.strictObject({ toolName: z.literal("Bash"), ruleContent: z.string() })]),
});

function sessionGrant(request: AgentPermissionRequest) {
  const command = request.input?.command;
  // Claude rules support globs and can prompt again for shell redirections.
  // Offer only the SDK's exact, single literal command, scoped to this session.
  if (
    request.kind !== "tool" ||
    request.name !== "Bash" ||
    request.mcp ||
    request.actions?.length ||
    request.metadata?.suppressAlwaysAllowRule === true ||
    typeof command !== "string" ||
    !/^[a-zA-Z0-9_./-]+(?: [a-zA-Z0-9_./-]+)*$/.test(command) ||
    request.suggestions?.length !== 1
  ) {
    return;
  }
  const grant = bashGrant.safeParse(request.suggestions[0]);
  if (!grant.success || grant.data.rules[0].ruleContent !== command) return;
  return { ...grant.data, destination: "session" };
}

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
        if (!accepted.success) return refusal(result);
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
          : refusal(result);
      },
    };
  }
  const grant = sessionGrant(request);
  const actions = request.actions?.length
    ? request.actions
    : [
        { id: "allow_once", label: "Allow once", behavior: "allow" },
        { id: "reject_once", label: "Deny", behavior: "deny" },
      ];
  const options = actions.map((action) => ({
    optionId: action.id,
    name: action.label,
    kind: action.behavior === "allow" ? "allow_once" : "reject_once",
  }));
  if (grant) {
    options.push({
      optionId: "allow_for_session",
      name: "Allow this command for this session",
      kind: "allow_always",
    });
  }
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
      options,
    },
    answer(result) {
      const choice = z
        .object({ outcome: z.object({ outcome: z.literal("selected"), optionId: z.string() }) })
        .safeParse(result);
      if (!choice.success) return refusal(result);
      if (grant && choice.data.outcome.optionId === "allow_for_session") {
        return { behavior: "allow", updatedPermissions: [grant] };
      }
      const action = actions.find((a) => a.id === choice.data.outcome.optionId);
      return action?.behavior === "allow"
        ? { behavior: "allow", selectedActionId: action.id }
        : refusal(result);
    },
  };
}
