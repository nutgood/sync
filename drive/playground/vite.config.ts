import { execFileSync } from "node:child_process";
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
  plugins: [svelte(), {
    name: "playground-notices",
    apply: "build",
    generateBundle(_, bundle) {
      // The font is a CSS asset. JS imports come from Vite's bundle graph
      // so that Drive-only dependencies stay out of the playground.
      const names = new Set(["@fontsource-variable/inter"]);
      for (const entry of Object.values(bundle)) {
        if (entry.type !== "chunk") continue;
        for (const id of Object.keys(entry.modules)) {
          const path = id.replaceAll("\\", "/").split("/node_modules/");
          if (path.length < 2) continue;
          const parts = path.at(-1)!.split("/");
          names.add(parts.slice(0, parts[0].startsWith("@") ? 2 : 1).join("/"));
        }
      }
      const script = fileURLToPath(new URL("../../scripts/playground-notices.py", import.meta.url));
      const source = execFileSync("python3", [script, ...names], { maxBuffer: 16 * 1024 * 1024 });
      this.emitFile({ type: "asset", fileName: "NOTICES.txt", source });
    },
  }],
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
