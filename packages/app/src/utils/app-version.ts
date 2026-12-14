import Constants from "expo-constants";
import { buildVersionLabel } from "@getpaseo/protocol/version-label";
import appPackage from "../../package.json";

function toVersionOrNull(value: unknown): string | null {
  if (typeof value !== "string") {
    return null;
  }

  const trimmed = value.trim();
  if (trimmed.length === 0) {
    return null;
  }

  return trimmed;
}

/**
 * The version shown to people: snapshot builds (not releases) show `<stamp>-<revision>` from the
 * EXPO_PUBLIC_SNAPSHOT_STAMP and EXPO_PUBLIC_SNAPSHOT_REVISION the build scripts pass. Compare
 * versions with resolveAppVersion.
 */
export function resolveAppVersionLabel(): string | null {
  const version = resolveAppVersion();
  const revision = toVersionOrNull(process.env.EXPO_PUBLIC_SNAPSHOT_REVISION);
  const stamp = toVersionOrNull(process.env.EXPO_PUBLIC_SNAPSHOT_STAMP);
  const iosSlot = toVersionOrNull(process.env.EXPO_PUBLIC_IOS_SLOT);
  return version
    ? `${buildVersionLabel(version, revision, stamp)}${iosSlot ? ` (${iosSlot})` : ""}`
    : null;
}

/**
 * The version a daemon shows people: its own label (`<stamp>-<revision>`, from host.info), or the
 * plain version when the daemon predates the label. Never compare this; use the plain version.
 */
export function resolveDaemonVersionLabel(
  info:
    | { versionLabel?: string | null; version?: string | null; revision?: string | null }
    | null
    | undefined,
): string | null {
  const label = toVersionOrNull(info?.versionLabel);
  if (label) return label;
  const version = toVersionOrNull(info?.version);
  return version ? buildVersionLabel(version, info?.revision) : null;
}

export function resolveAppVersion(): string | null {
  const packageVersion = toVersionOrNull(appPackage?.version);
  if (packageVersion) {
    return packageVersion;
  }

  const expoVersion = toVersionOrNull(Constants.expoConfig?.version);
  if (expoVersion) {
    return expoVersion;
  }

  const manifestVersion = toVersionOrNull(
    (Constants as unknown as { manifest?: { version?: unknown } }).manifest?.version,
  );
  if (manifestVersion) {
    return manifestVersion;
  }

  return null;
}
