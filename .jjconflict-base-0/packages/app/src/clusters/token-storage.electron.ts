import AsyncStorage from "@react-native-async-storage/async-storage";
import { getDesktopHost } from "@/desktop/host";
import type { ClusterStorage } from "./persistence";
import { moveOnRead } from "./secret-storage";

// Electron keeps tokens in the main process, encrypted with `safeStorage` (Keychain on macOS,
// DPAPI on Windows, the Secret Service on Linux). See packages/desktop/src/features/secret-store.ts.

function secrets() {
  const bridge = getDesktopHost()?.secrets;
  if (!bridge) throw new Error("Desktop secret store is unavailable");
  return bridge;
}

const secureStorage: ClusterStorage = {
  getItem: (key) => secrets().get(key),
  setItem: (key, value) => secrets().set(key, value),
  removeItem: (key) => secrets().delete(key),
};

export const clusterTokenStorage: ClusterStorage = moveOnRead({
  secure: secureStorage,
  legacy: AsyncStorage,
});
