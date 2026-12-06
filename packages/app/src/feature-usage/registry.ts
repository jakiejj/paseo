// Every UI feature the app counts. An id is recorded at its action point with
// `recordFeatureUse`; the full list is sent to the host so `paseo usage features --unused` can
// report ids with no uses. Design: docs/feature-usage.md.

export const FEATURE_IDS = [
  "sidebar.foldAll",
  "sidebar.unfoldAll",
  "composer.quoteReply",
  "message.reaction",
  "sideChat.open",
  "settings.hosts.open",
  "pairing.qr",
] as const;

export type FeatureId = (typeof FEATURE_IDS)[number];
