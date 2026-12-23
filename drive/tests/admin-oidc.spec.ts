import { randomBytes } from "node:crypto";
import { writeFileSync } from "node:fs";
import { join } from "node:path";
import type { APIRequestContext, Page } from "@playwright/test";
import { expect, Instance, test } from "./fixtures";
import { button, field, heading, screenshot } from "./actions";
import { Provider } from "./oidc-provider";

const auth=(token:string)=>({Authorization:"Bearer "+token});
const signIn=(page:Page)=>button(page,"Continue with Northwind");

async function issuer(setup:(d:Instance,p:Provider)=>void) {
  const d=new Instance();
  const p=new Provider();
  p.allowAdmin=true;
  const close=async()=>{await d.cleanup();await p.close();};
  try {
    await p.start();
    p.configure(d);
    d.environment.FSYNC_ADMIN_OIDC_USE_DRIVE="true";
    d.environment.FSYNC_ADMIN_OIDC_GROUPS='["sync-operators"]';
    setup(d,p);
    await d.start();
    return {d,p,close};
  } catch(e){await close();throw e;}
}

const endpoint=(d:Instance)=>d.origin+"/admin/api";
async function begin(request:APIRequestContext,d:Instance,base=endpoint(d)) {
  const start=await request.post(base+"/oidc/start",{data:{}});
  expect(start.status()).toBe(200);
  const {url,state,browser}=await start.json();
  const redirected=await request.get(url,{maxRedirects:0});
  expect(redirected.status()).toBe(302);
  const callback=new URL(redirected.headers().location);
  const code=callback.searchParams.get("code");
  const iss=callback.searchParams.get("iss");
  expect(!!code&&!!iss&&callback.searchParams.get("state")===state).toBe(true);
  return {code,iss,state,browser};
}

test("a dedicated identity provider grants admin access without enabling Drive OIDC or enrollment",async({page,request})=>{
  const {p,d,close}=await issuer((d,p)=>{
    p.override={groups:["staff","sync-operators"]};
    delete d.environment.FSYNC_ADMIN_OIDC_USE_DRIVE;
    for (const k of Object.keys(d.environment).filter(k=>k.startsWith("FSYNC_OIDC_"))) {
      d.environment[k.replace("FSYNC_OIDC_","FSYNC_ADMIN_OIDC_")]=d.environment[k];
      delete d.environment[k];
    }
  });
  try {
    const api=endpoint(d);
    expect((await (await request.get(d.origin+"/drive/config")).json()).oidc).toBeNull();
    expect((await request.post(api+"/login",{headers:auth(p.secret)})).status()).toBe(404);
    const config=await request.get(api+"/config");
    expect(config.headers()["cache-control"]).toBe("no-store");
    expect(await config.json()).toEqual({key:false,oidc:{name:p.name}});
    await page.goto(d.origin+"/admin/#users");
    await expect(signIn(page)).toBeEnabled();
    await expect(field(page,"Administrator key")).toHaveCount(0);
    await signIn(page).click();
    await expect(heading(page,"Users")).toBeVisible();
    await expect(page).toHaveURL(d.origin+"/admin/#users");
    const q=p.lastAuthorization!;
    expect(q.get("redirect_uri")).toBe(d.origin+"/admin/oidc/callback");
    expect(q.get("scope")?.split(" ")).toContain("groups");
    expect(q.get("prompt")).toBe("login");
    expect(p.exchanges).toBe(1);
    await expect(page.getByText(p.email,{exact:true})).toBeVisible();
    expect(await page.evaluate(()=>[localStorage.length,sessionStorage.length,document.cookie])).toEqual([0,0,""]);
    await page.getByRole("link",{name:"Instance",exact:true}).click();
    await expect(page.getByText("0 subjects · 1 group")).toBeVisible();
    await page.getByRole("link",{name:"Audit log"}).click();
    await expect(page.getByRole("table")).toContainText("Signed in");
    await expect(page.getByRole("table")).toContainText(p.email+" · OIDC ");
    await screenshot(page,"admin-oidc-audit");
    await button(page,"Sign out").click();
    await expect(signIn(page)).toBeEnabled();
    await signIn(page).click();
    await expect(heading(page,"Audit log")).toBeVisible();
    await expect(page.getByRole("table")).toContainText("Signed out");
    const exchanges=p.exchanges;
    await page.reload();
    await expect(heading(page,"Audit log")).toBeVisible();
    await expect(page.getByRole("table")).toContainText(p.email+" · OIDC ");
    expect(p.exchanges).toBe(exchanges);
    await button(page,"Sign out").click();
    await page.reload();
    await expect(signIn(page)).toBeEnabled();
    // The original setup invitation and the Drive account directory are untouched.
    const proof=await begin(request,d);
    const result=await request.post(api+"/oidc/finish",{data:proof});
    expect(result.status()).toBe(200);
    const login=await result.json();
    expect(login.method).toBe("oidc");
    expect(login.expires).toBeLessThanOrEqual(Date.now()+300_000);
    expect(Object.keys(login).sort()).toEqual(["expires","idle","method","operator","session"]);
    const headers=auth(login.session);
    expect((await (await request.get(api+"/summary",{headers})).json()).totals.people).toBe(0);
    expect((await (await request.get(api+"/invitations",{headers})).json()).invitations).toHaveLength(1);
    expect((await request.delete(api+"/session",{headers})).status()).toBe(204);
    expect((await request.get(api+"/summary",{headers})).status()).toBe(401);
    for(const sensitive of [p.secret,proof.browser,proof.code!,login.session]){
      expect(d.diagnostics.includes(sensitive)).toBe(false);
    }
  } finally{await close();}
});

test("operators can use an exact issuer subject or fall back to their key after a refusal",async({page})=>{
  const key=randomBytes(32).toString("hex");
  const {d,p,close}=await issuer((d,p)=>{
    const path=join(d.data,"operator");
    writeFileSync(path,key,{mode:0o600});
    d.environment.FSYNC_ADMIN_TOKEN_FILE=path;
    d.environment.FSYNC_ADMIN_OIDC_SUBJECTS='["user,27"]';
    delete d.environment.FSYNC_ADMIN_OIDC_GROUPS;
    p.subject="user";
  });
  try {
    await page.goto(d.origin+"/admin");
    await expect(signIn(page)).toBeEnabled();
    await screenshot(page,"admin-oidc");
    await page.setViewportSize({width:390,height:844});
    await screenshot(page,"admin-oidc-mobile");
    await signIn(page).click();
    await expect(page.getByRole("alert")).toContainText("no administrator access");
    expect(p.lastAuthorization?.get("scope")?.split(" ")).not.toContain("groups");
    await expect(page).toHaveURL(d.origin+"/admin/");
    expect(await page.evaluate(()=>sessionStorage.length)).toBe(0);
    await field(page,"Administrator key").fill(key);
    await button(page,"Sign in to admin").click();
    await expect(heading(page,"Overview")).toBeVisible();
    await button(page,"Show menu").click();
    await button(page,"Sign out").click();
    p.subject="user,27";
    p.verified=false;
    await signIn(page).click();
    await expect(heading(page,"Overview")).toBeVisible();
    await button(page,"Show menu").click();
    await expect(page.getByRole("complementary")).not.toContainText(p.email);
    await expect(page.getByRole("complementary")).toContainText("Operator");
  }finally{await close();}
});

test("Drive and operator grants are isolated, one-use and bound to the initiating tab and issuer",async({request})=>{
  const {d,p,close}=await issuer((d,p)=>{
    d.environment.FSYNC_OIDC_REGISTRATION="open";
    d.environment.FSYNC_ADMIN_OIDC_GROUP_SCOPE="";
    d.environment.FSYNC_ADMIN_OIDC_GROUP_CLAIM="roles";
    p.override={roles:["sync-operators"]};
  });
  try{
    const api=endpoint(d), drive=d.origin+"/drive";
    const user=await begin(request,d,drive);
    const operator=await begin(request,d);
    expect(p.lastAuthorization!.get("scope")!.split(" ")).not.toContain("groups");
    const finish=(data:object,base=api)=>request.post(base+"/oidc/finish",{data});
    expect((await finish(user)).status()).toBe(401);
    expect((await finish(operator,drive)).status()).toBe(401);
    expect((await finish({...operator,iss:"https://wrong.example"})).status()).toBe(401);
    expect((await finish({...operator,browser:user.browser})).status()).toBe(401);
    expect(p.exchanges).toBe(0);
    const userLogin=await (await finish(user,drive)).json();
    for(const t of [userLogin.token,p.appToken(p.id)]) {
      expect((await request.get(api+"/summary",{headers:auth(t)})).status()).toBe(401);
    }
    const ok=await finish(operator);
    expect(ok.status()).toBe(200);
    expect((await finish(operator)).status()).toBe(401);
    expect(p.exchanges).toBe(2);
    expect((await request.post(api+"/oidc/start",{data:{invite:"bad"}})).status()).toBe(422);
    expect((await request.post(api+"/oidc/start",{headers:{Origin:"https://other.example"},data:{}})).status()).toBe(403);
  } finally{await close();}
});

test("a normal user, a lookalike group and an unverified token cannot grant operator access",async({request})=>{
  const {d,p,close}=await issuer(()=>{});
  try {
    for (const [claims,status] of [
      [{},403],[{groups:"sync-operators"},403],[{groups:["SYNC-OPERATORS"]},403],
      [{groups:["sync-operators",true]},403],[{groups:["sync-operators"],aud:"wrong"},401],
      [{groups:["sync-operators"],nonce:"other"},401],[{groups:["sync-operators"],exp:1},401],
      [{groups:["sync-operators"]},401],
    ] as const) {
      p.override=claims;
      p.badSignature=!!claims.groups && Object.keys(claims).length===1 && status===401;
      const data=await begin(request,d);
      const result=await request.post(endpoint(d)+"/oidc/finish",{data});
      expect(result.status()).toBe(status);
      expect((await result.json()).session).toBeUndefined();
    }
  }finally{await close();}
});

test("invalid operator configuration fails closed even when Drive allows open registration",async()=>{
  for(const env of [
    {USE_DRIVE:"true"},
    {USE_DRIVE:"true",SUBJECTS:'["*"]'},
    {USE_DRIVE:"true",GROUPS:"operators"},
    {USE_DRIVE:"true",GROUPS:'["operators"]',CLIENT_ID:"other"},
    {USE_DRIVE:"true",GROUPS:'["operators"]',GROUP_CLAIM:"aud"},
    {GROUPS:'["operators"]'},
    {SUBJECT:"a"}
  ]) {
    const d=new Instance();
    try{
      d.environment={FSYNC_OIDC_ISSUER:"https://identity.example",FSYNC_OIDC_CLIENT_ID:"drive",FSYNC_OIDC_REGISTRATION:"open"};
      for(const [k,v] of Object.entries(env))d.environment["FSYNC_ADMIN_OIDC_"+k]=v;
      await expect(d.start()).rejects.toThrow(/FSYNC_ADMIN_OIDC_|separate admin provider/);
    }finally{await d.cleanup();}
  }
});

test("cancellation, a missing state and a stray callback discard the tab proof and clean the URL",async({page})=>{
  const {d,p,close}=await issuer(()=>{});
  try {
    p.deny=true;
    await page.goto(d.origin+"/admin/");
    await signIn(page).click();
    await expect(page.getByRole("alert")).toContainText("cancelled");
    p.deny=false;
    p.dropState=true;
    await signIn(page).click();
    await expect(page.getByRole("alert")).toContainText("doesn’t match");
    expect(await page.evaluate(()=>sessionStorage.length)).toBe(0);
    await page.goto(d.origin+"/admin/oidc/callback?code=stray&state=stray");
    await expect(page.getByRole("alert")).toContainText("same tab");
    await expect(page).toHaveURL(d.origin+"/admin/");
    expect(p.exchanges).toBe(0);
  } finally{await close();}
});
