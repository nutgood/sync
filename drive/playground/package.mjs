// Distribute the same build as a static directory and a single, offline file.
// Inlining is done here instead of embedding a second copy in the online build.
import { readFile, writeFile, readdir } from 'node:fs/promises';
import { gzipSync } from 'node:zlib';
import { zipSync } from 'fflate';
const dist = new URL('../../dist/', import.meta.url);
const root = new URL('playground/', dist);
const entries = {};
for (const file of await readdir(root, { recursive:true, withFileTypes:true })) {
  if (!file.isFile()) continue;
  const name = file.parentPath.endsWith('assets') ? 'assets/'+file.name : file.name;
  entries[name] = await readFile(new URL(name,root));
}
const get = ext => {
  const matches = Object.keys(entries).filter(p=>p.endsWith(ext));
  if(matches.length!==1) throw Error('Expected a single '+ext+' bundle, got '+matches.join(', '));
  return entries[matches[0]];
};
const css = get('.css').toString();
const js = get('.js').toString().replaceAll(/<\/script/gi,'<\\/script');
const wasm = gzipSync(get('.wasm'), { level:9 }).toString('base64');
const page = get('index.html').toString()
  .replace(/<link rel="stylesheet"[^>]*>/,()=>'<style>'+css+'</style>')
  .replace(/<script type="module"[^>]*><\/script>/,'')
  .replace('</body>',()=>'<script type="application/octet-stream" id="engine">'+wasm+'</script>\n<script type="module">'+js+'</script></body>');
if (page.includes('src="./assets/')||!page.includes('<style>')) throw Error('Unresolved static assets in standalone build.');
await writeFile(new URL('sync-playground.html',dist),page);
await writeFile(new URL('sync-playground.zip',dist),zipSync(entries,{level:9}));
