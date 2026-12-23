import { fileURLToPath } from "node:url";

// Resolve the locally built package exactly as a consumer would after
// npm install. Rebundling changes worker and Wasm names independently.
export default {
  resolve: {
    alias: {"@fsync/browser": fileURLToPath(new URL("../dist/index.js", import.meta.url))},
  },
  build: {target: "es2022"},
};
