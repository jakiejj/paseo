import { FEATURE_IDS, type FeatureId } from "./registry";
import { FeatureUsageRecorder, type FeatureUsageSend } from "./recorder";

export type { FeatureId } from "./registry";
export { settingsFeatureId, shortcutFeatureId } from "./registry";

export interface FeatureUsageConnection {
  /** The socket reconnected: the next flush sends the registry again. */
  reset(): void;
  /** Stop recording and flush what is waiting. */
  stop(): void;
}

let active: FeatureUsageRecorder | null = null;

/**
 * Start recording for one host. Call when the host's `server_info` advertises
 * `features.usageFeatures`. Counts go to the most recently connected such host.
 */
export function connectFeatureUsage(send: FeatureUsageSend): FeatureUsageConnection {
  active?.dispose();
  const recorder = new FeatureUsageRecorder({ send, registry: FEATURE_IDS });
  active = recorder;
  return {
    reset: () => recorder.resetConnection(),
    stop: () => {
      void recorder.flush();
      recorder.dispose();
      if (active === recorder) active = null;
    },
  };
}

/** Count one use of a feature. A no-op until a host that advertises the capability is connected. */
export function recordFeatureUse(id: FeatureId): void {
  active?.record(id);
}
