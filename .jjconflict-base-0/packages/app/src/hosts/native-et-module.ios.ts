import { requireOptionalNativeModule } from "expo-modules-core";
import type { NativeEtModule } from "./native-et";

export function getNativeEtModule(): NativeEtModule | null {
  const module = requireOptionalNativeModule<NativeEtModule>("PaseoEt");
  return module?.isAvailable() === true ? module : null;
}
