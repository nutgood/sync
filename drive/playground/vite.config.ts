import { readFileSync } from "node:fs";
import { defineConfig } from "vite";
import { svelte } from "@sveltejs/vite-plugin-svelte";
import { fileURLToPath } from "node:url";

const reference=readFileSync(new URL("../../docs/impl/api-coverage.md",import.meta.url),"utf8");
const calls=[...reference.matchAll(/^\| `((?:POST|GET|PUT|DELETE) [^`]+)` \| `([^`]+)`/gm)].map(m=>[m[1],m[2]]);
if(calls.length!==40) throw Error("Update the playground for the new API reference");
const protocol=readFileSync(new URL("../../PROTOCOL.md",import.meta.url),"utf8");
const endpointTable=protocol.split("### Endpoints\n")[1].split("### Delivery and coverage")[0];
const extensions=[
  ["POST /v1/spaces/{space_id}/manifests/edges","Space::put_many","Register edges for multiple manifests."],
  ["POST /v1/spaces/{space_id}/chunks/read-batch","Node::read_all","Combine overlapping small file reads."],
  ...[...endpointTable.matchAll(/^\| `([a-z-]+)` \| `([^`]+)` \| (.+) \|$/gm)]
    .map(m=>["POST /v1/references/"+m[1],m[2],m[3]]),
];
if(extensions.length!==19)throw Error("Update the playground for the optional Sync APIs");

export default defineConfig({
  define: { __REFERENCE_CALLS__:JSON.stringify(calls), __EXTENSION_CALLS__:JSON.stringify(extensions) },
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
