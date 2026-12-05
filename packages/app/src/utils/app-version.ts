import Constants from "expo-constants";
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
 * The version shown to people: snapshot builds (not releases) append the short commit hash the
 * build scripts pass as EXPO_PUBLIC_SNAPSHOT_REVISION. Compare versions with resolveAppVersion.
 */
export function resolveAppVersionLabel(): string | null {
  const version = resolveAppVersion();
  const revision = toVersionOrNull(process.env.EXPO_PUBLIC_SNAPSHOT_REVISION);
  return version && revision ? `${version}-${revision}` : version;
}

/**
 * The version a daemon shows people: its own label (`0.1.0-<revision>`, from host.info), or the
 * plain version when the daemon predates the label. Never compare this; use the plain version.
 */
export function resolveDaemonVersionLabel(
  info: { versionLabel?: string | null; version?: string | null } | null | undefined,
): string | null {
  return toVersionOrNull(info?.versionLabel) ?? toVersionOrNull(info?.version);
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
