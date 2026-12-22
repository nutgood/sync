import { svelte } from "@sveltejs/vite-plugin-svelte";
import { readFileSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { brotliCompressSync, constants, gzipSync } from "node:zlib";
import { defineConfig } from "vite";

export default defineConfig({
  plugins: [svelte(), {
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
    reportCompressedSize: false,
  },
  worker: { format: "es" },
});
