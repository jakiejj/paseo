import { fileURLToPath } from "node:url";
import { defineConfig } from "vitest/config";

// Local config so vitest does not pick up the monorepo root config.
export default defineConfig({
  resolve: {
    alias: [
      {
        find: /^@getpaseo\/protocol\/(.*)$/,
        replacement: fileURLToPath(new URL("../../packages/protocol/src/$1", import.meta.url)),
      },
    ],
  },
  test: { include: ["test/**/*.test.ts"], testTimeout: 10_000 },
});
