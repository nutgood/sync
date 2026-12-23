import { fileURLToPath } from "node:url";

// An ordinary ES module, ready to copy to a static host. Worker and WASM
// URLs resolve relative to the module, even under an application subpath.
export default {
  base: "./",
  build: {
    target: "es2022", assetsInlineLimit: 0,
    assetsDir: "",
    outDir: "../dist", emptyOutDir: true,
    rolldownOptions: {
      input: fileURLToPath(new URL("./browser/index.ts", import.meta.url)),
      preserveEntrySignatures: "strict",
      output: {entryFileNames: "index.js"},
    },
  },
  worker: {format: "es"},
};
