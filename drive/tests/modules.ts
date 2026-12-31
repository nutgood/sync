// Serve individual source modules to a real browser. Fault injection for a
// single class needs neither a Drive host, an account nor the Office suite.
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createServer, type ViteDevServer } from "vite";
import { test as base, expect, type Page } from "@playwright/test";
import { openModulePage } from "./fixtures";

const isolation={
  "Cross-Origin-Opener-Policy":"same-origin",
  "Cross-Origin-Embedder-Policy":"require-corp",
};

export { expect };
export const test=base.extend<{sources:Page},{vite:string}>({
  vite:[async({},use)=>{
    const cacheDir=await mkdtemp(join(tmpdir(),"drive-modules-"));
    let server:ViteDevServer|undefined;
    try {
      server=await createServer({
        cacheDir,logLevel:"error",
        // A late dependency discovery would reload the page mid-test.
        optimizeDeps:{noDiscovery:true,include:[]},
        server:{host:"127.0.0.1",port:0,strictPort:false,hmr:false,watch:null},
        // WebKit applies the isolation headers needed by Office only when
        // the document comes from the server, not from route.fulfill().
        plugins:[{name:"test-sources",configureServer({middlewares}){
          // Vite can answer a conditional request before applying its
          // configured headers. WebKit checks COEP on worker 304s too.
          middlewares.use((_,res,next)=>{
            for(const [name,value] of Object.entries(isolation)) res.setHeader(name,value);
            next();
          });
          middlewares.use("/blank",(_,res)=>{
            res.writeHead(200,{"Content-Type":"text/html"});
            res.end("<!doctype html><title>Sources</title><body>");
          });
        }}],
      });
      await server.listen();
      await use(server.resolvedUrls!.local[0]);
    } finally {
      await server?.close();
      await rm(cacheDir,{recursive:true,force:true});
    }
  },{scope:"worker"}],
  sources:async({page,vite,browserName},use)=>{
    // Chromium drops requests when any network interface on the machine
    // changes, such as for a container. Node carries the modules instead.
    // A long compilation can outlast an idle connection, so allow a retry.
    if(browserName==="chromium")
      await page.route(vite+"**",async route=>route.fulfill({response:await route.fetch({maxRetries:3})}));
    await openModulePage(page,vite);
    await use(page);
  },
});
