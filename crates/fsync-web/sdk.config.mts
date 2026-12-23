import { fileURLToPath } from "node:url";
import { readFileSync } from "node:fs";

const read = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");
const source = JSON.parse(read("./browser/package.json"));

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
  plugins: [{
    name: "sync-package",
    generateBundle(this: {emitFile(asset: {type: "asset"; fileName: string; source: string}): void}) {
      const manifest = {
        ...source,
        license: "SEE LICENSE IN LICENSE.md",
        exports: {".": {types: "./index.d.ts", default: "./index.js"}},
        main: "./index.js",
        types: "./index.d.ts",
      };
      this.emitFile({type: "asset", fileName: "package.json", source: JSON.stringify(manifest, null, 2) + "\n"});
      this.emitFile({type: "asset", fileName: "LICENSE.md", source: read("../../LICENSE.md")});
      this.emitFile({type: "asset", fileName: "README.md", source: read("./browser/README.md")});
    },
  }],
};
