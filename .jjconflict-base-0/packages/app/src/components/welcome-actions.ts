export type WelcomeActionKey =
  | "add-cluster"
  | "scan-qr"
  | "direct-connection"
  | "remote-ssh"
  | "remote-et"
  | "paste-pairing-link";

export interface WelcomeActionSpec {
  key: WelcomeActionKey;
  testID: string;
  primary: boolean;
}

const TEST_IDS: Record<WelcomeActionKey, string> = {
  "add-cluster": "welcome-add-cluster",
  "scan-qr": "welcome-scan-qr",
  "direct-connection": "welcome-direct-connection",
  "remote-ssh": "welcome-remote-ssh",
  "remote-et": "welcome-remote-et",
  "paste-pairing-link": "welcome-paste-pairing-link",
};

/**
 * The connect options the welcome screen offers, in order. Rust builds lead with Add cluster, the
 * same sheet the sidebar's cluster switcher opens: a cluster is how a Rust host is saved there.
 * Builds without a camera scanner (web, F-Droid) skip Scan QR. Remote ET needs the desktop's
 * `et` client or the native ET module.
 */
export function resolveWelcomeActions(input: {
  canScanQr: boolean;
  isElectron: boolean;
  canUseEt: boolean;
  isRustBuild: boolean;
}): WelcomeActionSpec[] {
  const keys: WelcomeActionKey[] = [];
  if (input.isRustBuild) keys.push("add-cluster");
  if (input.canScanQr) keys.push("scan-qr");
  keys.push("direct-connection");
  if (input.isElectron) keys.push("remote-ssh");
  if (input.canUseEt) keys.push("remote-et");
  keys.push("paste-pairing-link");
  return keys.map((key, index) => ({ key, testID: TEST_IDS[key], primary: index === 0 }));
}
