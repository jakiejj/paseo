import { Platform } from "react-native";
import Constants from "expo-constants";
import { buildVersionLabel } from "@getpaseo/protocol/version-label";
import { isNightlyVersion } from "@getpaseo/protocol/release-track";
import appPackage from "../../package.json";
import { buildEnv } from "@paseo/build-env";

// Set by a stamped web export (packages/app/build-env.cjs). A reused export keeps the label of the
// build that made it, so the deploy stamps its copy with the label of the build that uses it.
interface StampedBuildLabel {
  snapshotRevision: string;
  snapshotStamp: string;
}

function readStampedBuildLabel(): StampedBuildLabel | null {
  return (globalThis as { __PASEO_BUILD__?: StampedBuildLabel }).__PASEO_BUILD__ ?? null;
}

export interface AppVersionSource {
  packageVersion?: unknown;
  expoConfig?: {
    version?: unknown;
    ios?: { buildNumber?: unknown } | null;
    android?: { versionCode?: unknown } | null;
    extra?: Record<string, unknown> | null;
  } | null;
  manifest?: { version?: unknown } | null;
  platformOs?: string;
}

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
 * EXPO_PUBLIC_SNAPSHOT_STAMP and EXPO_PUBLIC_SNAPSHOT_REVISION the build scripts pass. The values
 * come from the `@paseo/build-env` module, not process.env: babel would inline process.env reads
 * into a transform Metro caches by file content. A stamped web export overrides them. Compare
 * versions with resolveAppVersion.
 */
export function resolveAppVersionLabel(): string | null {
  const version = resolveAppVersion();
  const stamped = readStampedBuildLabel();
  const revision = toVersionOrNull(stamped ? stamped.snapshotRevision : buildEnv.snapshotRevision);
  const stamp = toVersionOrNull(stamped ? stamped.snapshotStamp : buildEnv.snapshotStamp);
  const iosSlot = toVersionOrNull(buildEnv.iosSlot);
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

function toBuildNumberOrNull(value: unknown): string | null {
  if (typeof value === "number" && Number.isFinite(value) && value > 0) {
    return String(Math.trunc(value));
  }
  return toVersionOrNull(value);
}

function getDefaultSource(): AppVersionSource {
  return {
    packageVersion: appPackage?.version,
    expoConfig: Constants.expoConfig as AppVersionSource["expoConfig"],
    manifest: (Constants as unknown as { manifest?: { version?: unknown } }).manifest,
    platformOs: Platform.OS,
  };
}

export function resolveAppVersion(source: AppVersionSource = getDefaultSource()): string | null {
  const nightlyVersion = toVersionOrNull(source.expoConfig?.extra?.nightlyVersion);
  if (nightlyVersion) {
    return nightlyVersion;
  }

  const packageVersion = toVersionOrNull(source.packageVersion);
  if (packageVersion) {
    return packageVersion;
  }

  const expoVersion = toVersionOrNull(source.expoConfig?.version);
  if (expoVersion) {
    return expoVersion;
  }

  const manifestVersion = toVersionOrNull(source.manifest?.version);
  if (manifestVersion) {
    return manifestVersion;
  }

  return null;
}

/**
 * Formats the short commit and native build identifier shown under Settings -> About
 * when running a Nightly build (e.g. `428d938 · 0.999.0 (2026121401)` on iOS or
 * `428d938 · build 2026121401` on Android). Returns null for Stable/Beta builds.
 */
export function formatNightlyBuildDetails(
  source: AppVersionSource = getDefaultSource(),
): string | null {
  const appVersion = resolveAppVersion(source);
  if (!appVersion || !isNightlyVersion(appVersion)) {
    return null;
  }

  const parts: string[] = [];
  const nightlyCommit = toVersionOrNull(source.expoConfig?.extra?.nightlyCommit);
  if (nightlyCommit) {
    parts.push(nightlyCommit.slice(0, 7));
  }

  if (source.platformOs === "ios") {
    const iosBuild = toBuildNumberOrNull(source.expoConfig?.ios?.buildNumber);
    const expoVersion = toVersionOrNull(source.expoConfig?.version);
    if (iosBuild) {
      parts.push(expoVersion ? `${expoVersion} (${iosBuild})` : `(${iosBuild})`);
    }
  } else if (source.platformOs === "android") {
    const androidCode = toBuildNumberOrNull(source.expoConfig?.android?.versionCode);
    if (androidCode) {
      parts.push(`build ${androidCode}`);
    }
  }

  return parts.length > 0 ? parts.join(" · ") : null;
}
