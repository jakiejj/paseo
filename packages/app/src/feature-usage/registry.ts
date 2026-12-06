// Every UI feature the app counts. Ids are recorded at their action point with
// `recordFeatureUse`; the list is sent to the host so `paseo usage features --unused` can report
// ids with no uses. Shortcut ids are recorded but not registered: the keyboard action union is a
// type only, so they cannot be listed at runtime. Design: docs/feature-usage.md.

import type { KeyboardActionDefinition } from "@/keyboard/keyboard-action-dispatcher";
import { SETTINGS_SECTION_SLUGS, type SettingsSectionSlug } from "@/utils/host-routes";

const STATIC_FEATURE_IDS = [
  "sidebar.foldAll",
  "sidebar.unfoldAll",
  "sidebar.sort",
  "workspace.menu.open",
  "composer.quoteReply",
  "composer.quoteReplyDictation",
  "composer.sendNow",
  "message.reaction",
  "sideChat.open",
  "pairing.qr",
] as const;

export function settingsFeatureId(section: SettingsSectionSlug) {
  return `settings.${section}.open` as const;
}

export function shortcutFeatureId(action: KeyboardActionDefinition["id"]) {
  return `shortcut.${action}` as const;
}

export type FeatureId =
  | (typeof STATIC_FEATURE_IDS)[number]
  | ReturnType<typeof settingsFeatureId>
  | `shortcut.${KeyboardActionDefinition["id"]}`;

/** Ids the host can list as unused. */
export const FEATURE_IDS: readonly string[] = [
  ...STATIC_FEATURE_IDS,
  ...SETTINGS_SECTION_SLUGS.map((section) => settingsFeatureId(section)),
];
