import type { ClusterStorage } from "./persistence";

/**
 * A secure store that takes over keys from the plain store they used to live in. A read that
 * misses the secure store finds the old value, writes it to the secure store and deletes the old
 * copy, so each token moves once, on first use, and the plain store ends up empty.
 */
export function moveOnRead(input: {
  secure: ClusterStorage;
  legacy: ClusterStorage;
}): ClusterStorage {
  const { secure, legacy } = input;
  return {
    async getItem(key) {
      const value = await secure.getItem(key);
      if (value !== null) return value;
      const old = await legacy.getItem(key);
      if (old === null) return null;
      await secure.setItem(key, old);
      await legacy.removeItem(key);
      return old;
    },
    async setItem(key, value) {
      await secure.setItem(key, value);
      await legacy.removeItem(key);
    },
    async removeItem(key) {
      await secure.removeItem(key);
      await legacy.removeItem(key);
    },
  };
}
