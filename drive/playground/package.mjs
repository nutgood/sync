// Distribute the Vite build as both a static site and a single offline file.
import { readFile, writeFile, readdir } from "node:fs/promises";
import { gzipSync } from "node:zlib";
import { zipSync } from "fflate";

const dist = new URL("../../dist/", import.meta.url);
const root = new URL("playground/", dist);
const entries = {};
for (const name of ["index.html", "NOTICES.txt"]) {
  entries[name] = await readFile(new URL(name, root));
}
for (const name of (await readdir(new URL("assets/", root))).sort()) {
  if (!/^(engine_bg|index)-[\w-]+\.(css|js|wasm)$/.test(name)) {
    throw Error("Unexpected playground asset " + name);
  }
  const path = "assets/" + name;
  entries[path] = await readFile(new URL(path, root));
}
function get(ext) {
  const matches = Object.keys(entries).filter(p => p.endsWith(ext));
  if (matches.length !== 1) throw Error("Expected a single " + ext + " bundle, got " + matches.join(", "));
  return entries[matches[0]];
}
function packed(name, data) {
  const base64 = gzipSync(data, { level: 9 }).toString("base64");
  return '<script type="application/octet-stream" id="' + name + '">' + base64 + "</script>\n";
}

// Include the notices in both pages so they can be read after going offline.
// The site also has a plain text copy next to index.html.
const html = entries["index.html"].toString()
  .replace(/<script type="application\/octet-stream" id="notices">[A-Za-z0-9+/=]+<\/script>\n?/, "")
  .replace("</body>", () => packed("notices", entries["NOTICES.txt"]) + "</body>");
entries["index.html"] = Buffer.from(html);
await writeFile(new URL("index.html", root), html);

const css = get(".css").toString();
const js = get(".js").toString().replaceAll(/<\/script/gi, "<\\/script");
const wasm = get(".wasm");
if (wasm.includes("/.cargo/registry/src/") || wasm.includes("\\.cargo\\registry\\src\\")) {
  throw Error("The WebAssembly file contains local Cargo paths. Rebuild it with ./drive.sh playground.");
}
const page = html
  .replace(/<link rel="stylesheet"[^>]*>/, () => "<style>" + css + "</style>")
  .replace(/<script type="module"[^>]*><\/script>/, "")
  .replace("</body>", () => packed("engine", wasm) + '<script type="module">' + js + "</script></body>");
if (page.includes('src="./assets/') || !page.includes("<style>")) throw Error("Unresolved assets in standalone build.");
await writeFile(new URL("sync-playground.html", dist), page);
await writeFile(new URL("sync-playground.zip", dist), zipSync(entries, { level: 9, mtime: new Date(1980, 0, 1) }));
