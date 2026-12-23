// A loopback identity provider for browser tests. The Drive client must
// redeem a real, one-use authorization code with its original PKCE verifier.
// Signing keys, codes and credentials last for one test only.
import { createHash, generateKeyPairSync, randomBytes, sign } from "node:crypto";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import type { Instance } from "./fixtures";

const random=()=>randomBytes(32).toString("base64url");
const encoded=(value:unknown)=>Buffer.from(JSON.stringify(value)).toString("base64url");
export class Provider {
  readonly id="sync-browser";
  readonly secret=random();
  readonly name="Northwind";
  issuer="";
  subject="u-301";
  email="alex@example.org";
  verified=true;
  confidential=true;
  allowAdmin=false;
  lastAuthorization?:URLSearchParams;
  readonly publicApps=new Set<string>();
  override:Record<string,unknown>={};
  discovery:Record<string,unknown>={};
  badSignature=false;
  deny=false;
  dropState=false;
  authorizations=0;
  exchanges=0;
  readonly codes=new Map<string,URLSearchParams>();
  readonly keys=generateKeyPairSync("rsa",{modulusLength:2048});
  private server=createServer((req,res)=>{
    void this.handle(req,res).catch(()=>{res.writeHead(500).end();});
  });
  async start() {
    await new Promise<void>((resolve,reject)=>{
      this.server.once("error",reject);
      this.server.listen(0,"127.0.0.1",resolve);
    });
    const addr=this.server.address();
    if (!addr||typeof addr==="string") throw new Error("Could not start the local issuer");
    this.issuer="http://127.0.0.1:"+addr.port+"/realm";
  }
  async close() {
    return new Promise<void>(resolve=>{
      this.server.close(()=>resolve());
      this.server.closeAllConnections();
    });
  }
  configure(drive:Instance) {
    const env=drive.environment;
    env.FSYNC_OIDC_ISSUER=this.issuer;
    env.FSYNC_OIDC_CLIENT_ID=this.id;
    env.FSYNC_OIDC_NAME=this.name;
    if (this.confidential) {
      const file=join(drive.data,"provider-secret");
      writeFileSync(file,this.secret+"\n",{mode:0o600});
      env.FSYNC_OIDC_CLIENT_SECRET_FILE=file;
    }
  }
  appToken(clientId:string,overrides:Record<string,unknown>={}) {
    const now=Math.floor(Date.now()/1000);
    const header=encoded({alg:"RS256",typ:"JWT",kid:"test"});
    const body=encoded({iss:this.issuer,sub:this.subject,aud:clientId,azp:clientId,iat:now,exp:now+300,
      email:this.email,email_verified:this.verified,nonce:random(),...overrides});
    const data=header+"."+body;
    return data+"."+sign("sha256",Buffer.from(data),this.keys.privateKey).toString("base64url");
  }
  private async handle(req:IncomingMessage,res:ServerResponse) {
    const url=new URL(req.url!,this.issuer);
    const path=url.pathname;
    const json=(body:unknown,status=200)=>{
      res.writeHead(status,{"Content-Type":"application/json","Cache-Control":"no-store"}).end(JSON.stringify(body));
    };
    const invalid=()=>json({error:"invalid_request"},400);
    if(path==="/realm/.well-known/openid-configuration") return json({
      issuer:this.issuer,authorization_endpoint:this.issuer+"/authorize",token_endpoint:this.issuer+"/token",
      jwks_uri:this.issuer+"/keys",response_types_supported:["code"],subject_types_supported:["public"],
      code_challenge_methods_supported:["S256"],token_endpoint_auth_methods_supported:["client_secret_basic","none"],
      id_token_signing_alg_values_supported:["RS256"],...this.discovery,
    });
    if(path==="/realm/keys") return json({keys:[{kid:"test",alg:"RS256",use:"sig",...this.keys.publicKey.export({format:"jwk"})}]});
    if(path==="/realm/authorize") {
      const q=url.searchParams;
      const client=q.get("client_id") ?? "";
      const app=this.publicApps.has(client);
      const redirect=app?/^http:\/\/127\.0\.0\.1:\d+\/fsync\/oidc\/callback$/:
        this.allowAdmin?/^http:\/\/(?:127\.0\.0\.1|localhost):\d+\/(?:admin|drive)\/oidc\/callback$/:
        /^http:\/\/127\.0\.0\.1:\d+\/drive\/oidc\/callback$/;
      if ((!app && client!==this.id) || q.get("response_type")!=="code" || !q.get("state") || !q.get("nonce") ||
          q.get("code_challenge_method")!=="S256" || !q.get("code_challenge") || !q.get("scope")?.split(" ").includes("openid")
          || q.has("client_secret") || !redirect.test(q.get("redirect_uri")??"")) return invalid();
      this.lastAuthorization=q;
      this.authorizations++;
      const code=random();
      this.codes.set(code,q);
      const callback=new URL(q.get("redirect_uri")!);
      callback.searchParams.set("iss",this.issuer);
      if (!this.dropState) callback.searchParams.set("state",q.get("state")!);
      if (this.deny) callback.searchParams.set("error","access_denied");
      else callback.searchParams.set("code",code);
      res.writeHead(302,{Location:callback.href,"Cache-Control":"no-store"}).end();
      return;
    }
    if(path==="/realm/token" && req.method==="POST") {
      let body="";
      for await (const chunk of req) body+=chunk;
      const q=new URLSearchParams(body);
      const code=q.get("code")??"";
      const initial=this.codes.get(code);
      this.codes.delete(code);
      const client=initial?.get("client_id");
      const auth=this.confidential && client===this.id?
        req.headers.authorization==="Basic "+Buffer.from(this.id+":"+this.secret).toString("base64"):
        !req.headers.authorization && q.get("client_id")===client && !q.has("client_secret");
      if (!initial || !auth || q.get("grant_type")!=="authorization_code" ||
          initial.get("redirect_uri")!==q.get("redirect_uri") ||
          initial.get("code_challenge")!==createHash("sha256").update(q.get("code_verifier")??"").digest("base64url")) return invalid();
      this.exchanges++;
      const now=Math.floor(Date.now()/1000);
      const access=random();
      const header=encoded({alg:"RS256",typ:"JWT",kid:"test"});
      const payload=encoded({
        iss:this.issuer,aud:client,sub:this.subject,iat:now,exp:now+300,azp:client,
        email:this.email,email_verified:this.verified,nonce:initial.get("nonce"),
        at_hash:createHash("sha256").update(access).digest().subarray(0,16).toString("base64url"),
        ...this.override,
      });
      const signingInput=header+"."+payload;
      const signature=sign("sha256",Buffer.from(signingInput),this.keys.privateKey);
      if (this.badSignature) signature[0]^=1;
      return json({id_token:signingInput+"."+signature.toString("base64url"),access_token:access,token_type:"Bearer",expires_in:300});
    }
    res.writeHead(404).end();
  }
}
