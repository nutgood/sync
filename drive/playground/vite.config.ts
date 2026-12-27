import { readFileSync } from "node:fs";
import { defineConfig } from "vite";
import { svelte } from "@sveltejs/vite-plugin-svelte";
import { fileURLToPath } from "node:url";

const reference=readFileSync(new URL("../../docs/impl/api-coverage.md",import.meta.url),"utf8");
const calls=[...reference.matchAll(/^\| `((?:POST|GET|PUT|DELETE) [^`]+)` \| `([^`]+)`/gm)].map(m=>[m[1],m[2]]);
if(calls.length!==40) throw Error("Update the playground for the new API reference");

export default defineConfig({
  define: { __REFERENCE_CALLS__:JSON.stringify(calls) },
  root: fileURLToPath(new URL(".", import.meta.url)),
  plugins: [svelte()],
  base: "./",
  publicDir: false,
  build: {
    outDir: "../../dist/playground",
    emptyOutDir: true,
    target: "es2022",
    assetsInlineLimit: path => !path.endsWith(".wasm"),
    modulePreload: false,
    reportCompressedSize: false,
  },
});
