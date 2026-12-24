<script lang="ts">
  import { Database, HardDrive, HeartPulse, ShieldCheck, AppWindow, Cloud } from "@lucide/svelte";
  import Replicas from "./Replicas.svelte";
  import { binarySize } from "../common";
  import { percent, timestamp, type AdminApi, type Operator, type StorageSample, type Summary } from "./api";

  let {api,summary,operator}:{api:AdminApi;summary:Summary;operator?:Operator}=$props();
  const host=$derived(summary.host);
  let ready=$state<boolean>();
  let up=$state<boolean>();
  let sample=$state.raw<StorageSample | null>();
  const db=$derived(sample?.database);
  const volume=$derived(sample?.volume);
  const objects=$derived(host.objects);
  const identity={files:"Credential files","web-identity":"Workload identity",instance:"Instance role"};
  const free=$derived(volume ? percent(volume.available,volume.total) : 0);

  async function check(path:string) {
    try {return (await fetch(path,{credentials:"omit",cache:"no-store",signal:AbortSignal.timeout(5000)})).ok;}
    catch {return false;}
  }
  $effect(()=>{
    void summary.at;
    up=ready=undefined;
    sample=undefined;
    const abort=new AbortController();
    const deadline=setTimeout(()=>abort.abort(),7000);
    let active=true;
    void Promise.all([check("/healthz"),check("/readyz")]).then(([alive,connected])=>{
      if (active) {up=alive;ready=connected;}
    });
    void api.request<StorageSample>("/storage","GET",undefined,undefined,abort.signal)
      .then(data=>{if(active) sample=data;})
      .catch(()=>{if(active) sample=null;})
      .finally(()=>clearTimeout(deadline));
    return ()=>{active=false;clearTimeout(deadline);abort.abort();};
  });
</script>

<div class="op-heading">
  <div><h1>Instance</h1><p>{host.origin}</p></div>
  {#if sample}<span class="checked">Checked at {new Date(sample.at).toLocaleTimeString()}</span>{/if}
</div>
{#if host.cluster}<Replicas {api} {summary}/>{/if}
<div class="op-grid">
  <section class="op-panel" aria-label="Metadata database">
    <div class="op-panel-head">
      <h2><Database size={18}/>Metadata database</h2>
      {#if db?.kind==="postgres"}
        <span class={["op-status",{good:db.writable,warn:!db.writable}]}>{db.writable?"Writable":"Read only"}</span>
      {/if}
    </div>
    {#if db}
      <div class="measure">
        {#if db.kind==="foundationdb"}
          <div class="op-number">{host.backend}</div>
          <p>Distributed metadata store</p>
        {:else}
          <div class="op-number">{host.backend} {db.version}</div>
          <p>{db.bytes===null?"Size unavailable":binarySize(db.bytes)+(db.kind==="sqlite"?" in database pages":" on disk")}</p>
        {/if}
      </div>
      <dl class="op-details">
        {#if db.kind==="postgres"}
          <div><dt>Database transport</dt><dd>{db.tls==="off"?"No TLS":db.tls??"Unknown"}</dd></div>
          <div><dt>Connection pool</dt><dd>{db.poolOpen} open · {db.poolIdle} idle · {host.pool} max</dd></div>
        {:else if db.kind==="foundationdb"}
          <div><dt>Client API</dt><dd>{db.apiVersion}</dd></div>
          <div><dt>Read version</dt><dd>{db.readVersion}</dd></div>
        {:else}
          <div><dt>Connection</dt><dd>Local file</dd></div>
          <div><dt>Journal</dt><dd>Write-ahead log</dd></div>
        {/if}
      </dl>
    {:else}
      <p class="op-empty">{sample===undefined?"Checking database…":"Database details unavailable. Refresh to retry."}</p>
    {/if}
  </section>
  {#if objects}
  <section class="op-panel" aria-label="Object storage">
    <div class="op-panel-head">
      <h2><Cloud size={19}/>Object storage</h2>
      <span>S3 · {objects.region}</span>
    </div>
    <div class="measure">
      <div class="op-number">{binarySize(summary.totals.stored)} <span>across accounts</span></div>
      <p class="bucket"><bdi>{objects.bucket}/{objects.prefix}</bdi></p>
    </div>
    <dl class="op-details">
      <div><dt>Authentication</dt><dd>{identity[objects.auth]}</dd></div>
      <div><dt>Concurrent requests</dt><dd>{objects.maxRequests} per process</dd></div>
      <div><dt>Earliest cleanup</dt><dd>
        {#if sample===undefined}Checking…
        {:else if !sample?.cleanup}Unavailable
        {:else if sample.cleanup.next===null}Queue empty
        {:else}{timestamp(sample.cleanup.next)}{sample.cleanup.next<=sample.at?" · Due":""}
        {/if}
      </dd></div>
    </dl>
  </section>
  {:else}
  <section class="op-panel" aria-label="File volume">
    <div class="op-panel-head">
      <h2><HardDrive size={19}/>File volume</h2>
      {#if volume}<span>{free}% available</span>{/if}
    </div>
    {#if volume}
      <div class="measure">
        <div class="op-number">{binarySize(volume.available)} <span>available</span></div>
        <p>{binarySize(volume.total)} total capacity on the {host.requireNfs?"NFS export":"file system"}</p>
        <progress aria-label="Space available to Drive" value={volume.available} max={volume.total}></progress>
      </div>
      <dl class="op-details">
        <div><dt>Stored across accounts</dt><dd>{binarySize(summary.totals.stored)}</dd></div>
        <div><dt>Default account quota</dt><dd>{binarySize(host.defaultQuota)}</dd></div>
      </dl>
    {:else}
      <p class="op-empty">{sample===undefined?"Checking volume…":"Volume details unavailable. Refresh to retry."}</p>
    {/if}
  </section>
  {/if}
</div>
{#if !host.cluster}<Replicas {api} {summary}/>{/if}
<section class="op-panel browsers" aria-label="Browser apps">
  <div class="op-panel-head"><h2><AppWindow size={19}/>Browser apps</h2><span>{host.apps.length} trusted {host.apps.length===1?"origin":"origins"}</span></div>
  {#each host.apps as app (app.clientId)}
    <div class="browser">
      <div><span>Client ID</span><bdi>{app.clientId}</bdi></div>
      <div><span>Origin</span><bdi>{app.origin}</bdi></div>
      {#if host.login.oidc}<div><span>Sign-in callback</span><bdi>{app.callback}</bdi></div>{/if}
    </div>
  {/each}
</section>
<div class="op-grid">
  <section class="op-panel">
    <div class="op-panel-head"><h2><HeartPulse size={19}/>Health</h2></div>
    <dl class="op-details">
      <div><dt>Process</dt><dd><span class={["op-status",{good:up,warn:up===false}]}>{up===undefined?"Checking":up?"Running":"Unreachable"}</span></dd></div>
      <div><dt>Storage</dt><dd><span class={["op-status",{good:ready,warn:ready===false}]}>{ready===undefined?"Checking":ready?"Ready":"Unavailable"}</span></dd></div>
      <div><dt>Background workers</dt><dd>{host.workers?"Enabled":"Disabled"}</dd></div>
      {#if !host.cluster}
        <div><dt>Live connections</dt><dd>{host.connections}</dd></div>
        <div><dt>Started</dt><dd>{timestamp(host.started)}</dd></div>
      {/if}
      <div><dt>Server version</dt><dd>{host.version}</dd></div>
    </dl>
  </section>
  <section class="op-panel">
    <div class="op-panel-head"><h2><ShieldCheck size={18}/>Access</h2></div>
    <dl class="op-details">
      <div><dt>Local sign-in</dt><dd>{host.login.local?"Enabled · Invitation only":"Disabled"}</dd></div>
      <div><dt>OpenID Connect</dt><dd>{host.login.oidc?.name??"Disabled"}</dd></div>
      {#if host.login.oidc}
        <div><dt>Issuer</dt><dd>{host.login.oidc.issuer}</dd></div>
        <div><dt>Additional Sync clients</dt><dd>{host.login.oidc.syncClients}</dd></div>
        <div><dt>Provider registration</dt><dd>{host.login.oidc.registration==="open"?"All provider users":"Invitation only"}</dd></div>
      {/if}
      <div><dt>Sync session lifetime</dt><dd>{host.sessionSeconds/60} min</dd></div>
      <div><dt>Forwarded client addresses</dt><dd>{host.proxy?"Trusted proxy":"Ignored"}</dd></div>
      <div><dt>Administrator key</dt><dd>{host.adminLogin.key?"Enabled":"Disabled"}</dd></div>
      {#if host.adminLogin.oidc}
        {const sso=$derived(host.adminLogin.oidc)}
        <div><dt>Admin OIDC</dt><dd>{sso.name} · {sso.issuer}</dd></div>
        <div><dt>Admin allowlist</dt><dd>{sso.subjects} {sso.subjects===1?"subject":"subjects"} · {sso.groups} {sso.groups===1?"group":"groups"}</dd></div>
      {/if}
      <div><dt>Administrator session</dt><dd>30 min idle · 8 hours maximum</dd></div>
      {#if operator?.method==="oidc"}
        <div><dt>Signed in as</dt><dd><bdi>{operator.operator}</bdi></dd></div>
        <div><dt>Session expires by</dt><dd>{timestamp(operator.expires)}</dd></div>
      {/if}
    </dl>
  </section>
</div>

<style>
  .op-heading p { overflow-wrap:anywhere }
  .checked { flex:none; font-size:12px; color:var(--muted) }
  .measure { position:relative; min-height:98px; padding:16px 22px 17px }
  .measure p { font-size:12px; line-height:1.55; color:var(--muted) }
  .bucket { overflow-wrap:anywhere; font-family:ui-monospace,monospace }
  .measure .op-number { margin:0 0 4px; overflow-wrap:anywhere }
  .measure .op-number span { font:500 14px Inter,system-ui,sans-serif; letter-spacing:0; color:var(--muted) }
  .measure progress { margin:0; position:absolute; bottom:0; width:calc(100% - 44px) }
  .measure progress::-webkit-progress-value { background:#169b87 }
  .measure progress::-moz-progress-bar { background:#169b87 }
  .op-panel { min-height:272px }
  .op-panel.browsers { min-height:0; margin-bottom:20px }
  .browser { display:grid; gap:14px; grid-template-columns:minmax(110px,.6fr) 1fr 1.5fr; font-size:13px; padding:16px 22px }
  .browser+.browser { border-top:1px solid var(--line) }
  .browser span { display:block; font-size:12px; color:var(--muted); margin-bottom:5px }
  .browser bdi { overflow-wrap:anywhere; font-weight:550 }
  @media(max-width:760px) { .browser { grid-template-columns:1fr; padding-inline:15px } }
  @media(max-width:560px) {
    .measure { padding-inline:15px }
    .measure progress { width:calc(100% - 30px) }
    .op-heading { flex-wrap:wrap; gap:8px }
  }
</style>
