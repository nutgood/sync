import { svelte } from "@sveltejs/vite-plugin-svelte";
import { readFileSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { brotliCompressSync, constants, gzipSync } from "node:zlib";
import { defineConfig } from "vite";

export default defineConfig({
  plugins: [svelte(), {
    // Use Vite's dependency graph with retryable loading for optional
    // parts of Drive. Keep this hook covered by the outage tests when
    // updating Vite. The worker and playground builds use other configs.
    name: "drive-preload",
    apply: "build",
    enforce: "post",
    transform(_,id) {
      if (id==="\0vite/preload-helper.js")
        return 'export { preload as __vitePreload } from "/src/preload.ts"';
    },
  }, {
    name: "drive-precompress",
    apply: "build",
    enforce: "post",
    writeBundle(options, bundle) {
      // Read the final bytes after Vite has substituted the worker URL and
      // preload dependencies. Earlier hooks may still contain placeholders.
      for (const name of Object.keys(bundle)) {
        if (!/\.(wasm|js|css)$/.test(name)) continue;
        const path = resolve(options.dir ?? "dist",name);
        const source = readFileSync(path);
        writeFileSync(path+".br",brotliCompressSync(source, {params:{[constants.BROTLI_PARAM_QUALITY]:9}}));
        writeFileSync(path+".gz",gzipSync(source,{level:9}));
      }
    },
  }],
  build: {
    target: "es2022",
    assetsInlineLimit: 0,
    modulePreload: {
      // Include the entry even if it has no dependencies of its own.
      resolveDependencies(file,deps,{hostType}) {
        return hostType==="js" ? [file,...deps.filter(dep=>dep!==file)] : deps;
      },
    },
    reportCompressedSize: false,
  },
  worker: { format: "es" },
});
