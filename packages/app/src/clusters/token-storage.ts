import AsyncStorage from "@react-native-async-storage/async-storage";
import type { ClusterStorage } from "./persistence";

// Browser web has no OS keychain to reach, so cluster tokens stay in AsyncStorage (localStorage).
// iOS/Android use `token-storage.native.ts`, Electron uses `token-storage.electron.ts`.
export const clusterTokenStorage: ClusterStorage = AsyncStorage;
