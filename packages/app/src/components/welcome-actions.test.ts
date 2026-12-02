import { describe, expect, it } from "vitest";
import { resolveWelcomeActions } from "./welcome-actions";

function summarize(actions: ReturnType<typeof resolveWelcomeActions>): string[] {
  return actions.map((action) => (action.primary ? `${action.key}*` : action.key));
}

describe("resolveWelcomeActions", () => {
  it("leads with Add cluster in Rust builds", () => {
    expect(
      summarize(
        resolveWelcomeActions({
          canScanQr: false,
          isElectron: false,
          canUseEt: false,
          isRustBuild: true,
        }),
      ),
    ).toEqual(["add-cluster*", "direct-connection", "paste-pairing-link"]);
    expect(
      summarize(
        resolveWelcomeActions({
          canScanQr: true,
          isElectron: false,
          canUseEt: false,
          isRustBuild: true,
        }),
      ),
    ).toEqual(["add-cluster*", "scan-qr", "direct-connection", "paste-pairing-link"]);
  });

  it("keeps the existing options when the build is not Rust", () => {
    expect(
      summarize(
        resolveWelcomeActions({
          canScanQr: false,
          isElectron: false,
          canUseEt: false,
          isRustBuild: false,
        }),
      ),
    ).toEqual(["direct-connection*", "paste-pairing-link"]);
    expect(
      summarize(
        resolveWelcomeActions({
          canScanQr: true,
          isElectron: false,
          canUseEt: false,
          isRustBuild: false,
        }),
      ),
    ).toEqual(["scan-qr*", "direct-connection", "paste-pairing-link"]);
  });

  it("offers Remote SSH after Direct connection in Electron", () => {
    expect(
      summarize(
        resolveWelcomeActions({
          canScanQr: false,
          isElectron: true,
          canUseEt: false,
          isRustBuild: true,
        }),
      ),
    ).toEqual(["add-cluster*", "direct-connection", "remote-ssh", "paste-pairing-link"]);
  });

  it("offers Remote ET after Remote SSH when an ET client is available", () => {
    expect(
      summarize(
        resolveWelcomeActions({
          canScanQr: false,
          isElectron: true,
          canUseEt: true,
          isRustBuild: false,
        }),
      ),
    ).toEqual(["direct-connection*", "remote-ssh", "remote-et", "paste-pairing-link"]);
  });

  it("gives every option its own test id", () => {
    const actions = resolveWelcomeActions({
      canScanQr: true,
      isElectron: true,
      canUseEt: true,
      isRustBuild: true,
    });
    expect(actions.map((action) => action.testID)).toEqual([
      "welcome-add-cluster",
      "welcome-scan-qr",
      "welcome-direct-connection",
      "welcome-remote-ssh",
      "welcome-remote-et",
      "welcome-paste-pairing-link",
    ]);
  });
});
