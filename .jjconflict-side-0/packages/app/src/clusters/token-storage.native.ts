import AsyncStorage from "@react-native-async-storage/async-storage";
import * as SecureStore from "expo-secure-store";
import type { ClusterStorage } from "./persistence";
import { moveOnRead } from "./secret-storage";

// iOS Keychain / Android Keystore. Readable after the first unlock so the app can reconnect a
// cluster from the background.
const OPTIONS: SecureStore.SecureStoreOptions = {
  keychainAccessible: SecureStore.AFTER_FIRST_UNLOCK,
};

/** SecureStore keys allow only letters, digits, ".", "-" and "_". */
function secureKey(key: string): string {
  return key.replace(/[^A-Za-z0-9._-]/g, "_");
}

const secureStorage: ClusterStorage = {
  getItem: (key) => SecureStore.getItemAsync(secureKey(key), OPTIONS),
  setItem: (key, value) => SecureStore.setItemAsync(secureKey(key), value, OPTIONS),
  removeItem: (key) => SecureStore.deleteItemAsync(secureKey(key), OPTIONS),
};

export const clusterTokenStorage: ClusterStorage = moveOnRead({
  secure: secureStorage,
  legacy: AsyncStorage,
});
