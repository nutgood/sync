import { defineConfig } from "vite";
import { svelte } from "@sveltejs/vite-plugin-svelte";
import { fileURLToPath } from "node:url";

import { calls,extensions,appCalls,sources,derivations } from "./source-index.ts";

import {purposes} from "./src/purposes.ts";
import {terms,named} from "./src/guide/terms/index.ts";

for(const term of terms) {
  if(term.source && !Object.hasOwn(sources.index,term.source)) {
    throw new Error("No Rust source for "+term.name+" ("+term.source+")");
  }
}

const jobs=new Set(purposes.map(p=>p.context));
if(jobs.size!==purposes.length || jobs.size!==derivations.length){
  throw new Error("Each registered key derivation needs one entry in the guide.");
}
for(const {name,context} of derivations){
  const p=purposes.find(job=>job.context===context);
  if(!p || !Object.hasOwn(sources.index,p.source) || !named.has(p.term)){
    throw new Error("No explanation, glossary entry or Rust source for "+name);
  }
}
export default defineConfig({
  define: { __REFERENCE_CALLS__:JSON.stringify(calls), __EXTENSION_CALLS__:JSON.stringify(extensions),
    __APP_CALLS__:JSON.stringify(appCalls), __RUST_SOURCES__:JSON.stringify(sources) },
  root: fileURLToPath(new URL(".", import.meta.url)),
  plugins: [svelte()],
  base: "./",
  publicDir: false,
  build: {
    outDir: "../../dist/playground",
    emptyOutDir: true,
    target: "es2022",
    // Keep the complete guide and the source reader in one offline module.
    chunkSizeWarningLimit: 1024,
    assetsInlineLimit: path => !path.endsWith(".wasm"),
    modulePreload: false,
    reportCompressedSize: false,
  },
});
