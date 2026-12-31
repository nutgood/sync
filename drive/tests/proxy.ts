import { once } from "node:events";
import { createServer, request } from "node:http";
import type { Duplex } from "node:stream";
import { Instance } from "./fixtures";
import { forwardUpgrade, loopbackPort } from "./ports";

// A real proxy in front of a Drive host. Page routes do not see the requests
// of a shared worker, so faults for several tabs have to happen out here.
export async function proxied() {
  let port: string | undefined;
  const sockets=new Set<Duplex>();
  const site={
    seen:[] as string[],
    // Return a status to answer in place of the host. Wait to hold a request.
    fault:undefined as ((path:string)=>number|undefined|Promise<void>)|undefined,
    blockUpgrades:false,
    blockedUpgrades:0,
    server:new Instance(),
    origin:"",
    async close() {
      proxy.close();
      proxy.closeAllConnections();
      for (const socket of sockets) socket.destroy();
      await site.server.cleanup();
    },
  };
  const proxy=createServer(async(req,res)=>{
    if (!port) { req.resume(); res.writeHead(503).end(); return; }
    const path=new URL(req.url!,"http://localhost").pathname;
    site.seen.push(path);
    const status=await site.fault?.(path);
    if (status) { req.resume(); res.writeHead(status).end(); return; }
    const upstream=request({hostname:"127.0.0.1",port,path:req.url,headers:req.headers,method:req.method},reply=>{
      res.writeHead(reply.statusCode!,reply.headers);
      reply.pipe(res);
    });
    upstream.on("error",()=>res.destroy());
    res.on("close",()=>upstream.destroy());
    req.pipe(upstream);
  });
  proxy.on("upgrade",(req,socket,head)=>{
    if (!port || site.blockUpgrades) {
      site.blockedUpgrades++;
      socket.destroy();
      return;
    }
    forwardUpgrade(Number(port),sockets,req,socket,head);
  });
  try {
    proxy.listen(0,"127.0.0.1");
    await once(proxy,"listening");
    const address=proxy.address();
    if (!address || typeof address==="string") throw new Error("Missing proxy address");
    site.origin="http://127.0.0.1:"+address.port;
    site.server.environment.DRIVE_PUBLIC_URL=site.origin;

    // Bind the proxy first so it cannot take the port selected for Drive.
    // Another process can still claim it between the probe and the bind.
    // Only reselect on a bind failure, before sending any requests.
    for (let attempt=0; ; attempt++) {
      const target=await loopbackPort();
      site.server.origin="http://127.0.0.1:"+target;
      try {
        await site.server.start(true);
        port=target;
        return site;
      } catch (err) {
        if (attempt || !/^Error: Os \{ code: \d+, kind: AddrInUse,/.test(site.server.diagnostics)) throw err;
        console.warn("Drive test port was in use. Selecting a new loopback port.");
      }
    }
  } catch (err) { await site.close(); throw err; }
}
