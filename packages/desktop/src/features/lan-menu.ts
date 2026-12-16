import { app, dialog } from "electron";
import { join } from "node:path";
import { resolveRustDaemonHome } from "../daemon/daemon-flavor.js";
import { lanDaemon } from "../daemon/rust-daemon-manager.js";
import { LanGateway } from "./lan.js";

export function installLanMenu(): () => void {
  const failure = () =>
    dialog.showErrorBox(
      "LAN access unavailable",
      "Check local network permission and that the RS daemon is running on loopback.",
    );
  let gateway: LanGateway;
  try {
    gateway = new LanGateway(join(resolveRustDaemonHome(), "lan"), {
      ...lanDaemon,
      failure,
      async approve(code) {
        const { response } = await dialog.showMessageBox({
          type: "warning",
          message: "Allow this iPhone full access to Paseo?",
          detail:
            "Approve only if your iPhone displays " +
            code +
            ". This allows control of agents, files, terminals and connected hosts.",
          buttons: ["Deny", "Allow matching device"],
          defaultId: 0,
          cancelId: 0,
        });
        return response === 1;
      },
    });
  } catch {
    return failure;
  }
  if (gateway.enabled) void gateway.start().catch(failure);
  app.once("before-quit", () => gateway.stop());
  async function manage() {
    const devices = gateway.devices;
    const { response } = await dialog.showMessageBox({
      message: "Trusted devices",
      detail:
        "Choose Pair iPhone, then open Add host → Direct → Find nearby Macs on the iPhone. Select a device below to revoke its access.",
      buttons: [
        "Close",
        "Pair iPhone",
        gateway.enabled ? "Disable LAN" : "Enable LAN",
        ...devices.map((d) => "Revoke iPhone • " + new Date(d.added).toLocaleString()),
      ],
      defaultId: 0,
      cancelId: 0,
    });
    if (response === 1) {
      await lanDaemon.port();
      await gateway.start(true);
      await dialog.showMessageBox({
        message: "Ready for an iPhone",
        detail:
          "LAN access is enabled. You have two minutes to request pairing. Compare the codes on both devices before approving.",
      });
    } else if (response === 2) {
      if (gateway.enabled) gateway.stop(true);
      else await gateway.start();
    } else if (response >= 3) {
      const device = devices[response - 3];
      if (device) await gateway.revoke(device.name);
    }
  }
  return () => {
    void manage().catch(failure);
  };
}
