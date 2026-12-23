// Bundle the recorded benchmarks, type and icons into one offline report.
import { build } from "vite";
import { svelte } from "@sveltejs/vite-plugin-svelte";
import { readFile, writeFile, mkdir } from "node:fs/promises";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../../", import.meta.url));
const output = resolve(process.argv[2] ?? join(root, "..", "dist", "sync-performance.html"));
const result = await build({
  root,
  publicDir: false,
  configFile: false,
  plugins: [svelte({ configFile: false })],
  define: { "process.env.NODE_ENV": JSON.stringify("production") },
  build: {
    target: "es2022",
    minify: true,
    write: false,
    cssCodeSplit: false,
    lib: { entry: join(root, "demo/performance/main.ts"), name: "SyncReport", formats: ["iife"] },
  },
});
const assets = [result].flat().flatMap((r) => r.output);
const js = assets.find((a) => a.type === "chunk").code;
const css = assets.find((a) => a.fileName.endsWith(".css")).source;
const read = (name) => readFile(join(root, "node_modules", name));
const font = (await read("@fontsource-variable/inter/files/inter-latin-wght-normal.woff2")).toString(
  "base64",
);
const credits = await Promise.all(
  ["svelte/LICENSE.md", "@lucide/svelte/LICENSE", "@fontsource-variable/inter/LICENSE"].map(read),
);
const html = `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,viewport-fit=cover">
<meta name="color-scheme" content="light dark">
<title>Sync · Performance</title>
<style>
@font-face{font-family:Inter;src:url(data:font/woff2;base64,${font}) format("woff2");font-weight:100 900;font-display:swap}
${css}
</style>
</head>
<body>
<div id="report"></div>
<noscript>Enable JavaScript to explore the recorded data.</noscript>
<script>${js.replaceAll(/<\/script/gi, "<\\/script")}</script>
<script type="text/plain" id="licenses">${credits.join("\n\n")}</script>
</body>
</html>`;
if (html.includes(root) || /<(script|link) [^>]*(src|href)="(?!data:)/i.test(html))
  throw new Error("The report must be self-contained");
await mkdir(dirname(output), { recursive: true });
await writeFile(output, html);
console.log(output);
