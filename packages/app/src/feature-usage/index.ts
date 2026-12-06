import { FEATURE_IDS, type FeatureId } from "./registry";
import { FeatureUsageRecorder, type FeatureUsageSend } from "./recorder";

export type { FeatureId } from "./registry";

let active: FeatureUsageRecorder | null = null;

/**
 * Start recording for one host. Call when the host's `server_info` advertises
 * `features.usageFeatures`; the returned function stops recording and flushes what is waiting.
 */
export function connectFeatureUsage(send: FeatureUsageSend): () => void {
  active?.dispose();
  const recorder = new FeatureUsageRecorder({ send, registry: FEATURE_IDS });
  active = recorder;
  return () => {
    void recorder.flush();
    recorder.dispose();
    if (active === recorder) active = null;
  };
}

/** The connection dropped or reconnected: the next flush sends the registry again. */
export function resetFeatureUsageConnection(): void {
  active?.resetConnection();
}

/** Count one use of a feature. A no-op until a host that advertises the capability is connected. */
export function recordFeatureUse(id: FeatureId): void {
  active?.record(id);
}
