import type { ConnectionOffer } from "@getpaseo/protocol/connection-offer";
import { i18n } from "@/i18n/i18next";
import { isRustDaemonAdapterBuild } from "@/rust-host/adapter-build";

/** FORK(rs-relay): a Paseo RS app cannot speak to the TypeScript daemon behind another offer. */
export function assertRustOffer(offer: ConnectionOffer): void {
  if (!isRustDaemonAdapterBuild) return;
  if ("runtime" in offer && offer.runtime === "rs") return;
  throw new Error(i18n.t("rustRelay.otherRuntime"));
}
