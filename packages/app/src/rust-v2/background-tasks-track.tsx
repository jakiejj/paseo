import { useMemo } from "react";
import { BackgroundWorkTrack } from "@/background-work";
import type { TopicSource } from "@/subscriptions/source";
import { BACKGROUND_TASKS_CAPABILITY, createRustBackgroundWorkModel } from "./background-tasks";
import { useRustAgentRecord } from "./hooks";
import { useRustSource } from "./source";
import { agentTasksTopic } from "./topics";
import { topicValue, useRustTopic } from "./use-topic";

interface RustDaemonBackgroundTasksTrackProps {
  serverId: string;
  agentId: string;
}

/**
 * The background tasks the Rust daemon reports for the agent (`agent.tasks`), above the composer.
 * Renders nothing on the TypeScript daemon or when the agent has no `background_tasks` capability.
 */
export function RustDaemonBackgroundTasksTrack({
  serverId,
  agentId,
}: RustDaemonBackgroundTasksTrackProps) {
  const source = useRustSource(serverId);
  if (!source) return null;
  return <BackgroundTasksTrack serverId={serverId} agentId={agentId} source={source} />;
}

function BackgroundTasksTrack({
  serverId,
  agentId,
  source,
}: RustDaemonBackgroundTasksTrackProps & { source: TopicSource }) {
  const agent = useRustAgentRecord(serverId, source, agentId);
  const available = agent?.capabilities?.includes(BACKGROUND_TASKS_CAPABILITY) ?? false;
  const model = useMemo(
    () => (available ? createRustBackgroundWorkModel(serverId, source, agentId) : null),
    [available, serverId, source, agentId],
  );
  const tasks = topicValue(
    useRustTopic(serverId, source, agentTasksTopic, available ? { id: agentId } : null),
  );
  if (!model) return null;
  return <BackgroundWorkTrack model={model} count={tasks?.length ?? 0} />;
}
