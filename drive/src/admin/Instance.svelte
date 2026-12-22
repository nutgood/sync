<script lang="ts">
  import { Database, HeartPulse, ShieldCheck } from "@lucide/svelte";
  import { readable } from "../common";
  import { timestamp, type Summary } from "./api";
  let {summary}:{summary:Summary}=$props();
  const host=$derived(summary.host);
  let ready=$state<boolean>();
  let up=$state<boolean>();
  async function check(path:string) {
    try {return (await fetch(path,{credentials:"omit",cache:"no-store",signal:AbortSignal.timeout(5000)})).ok;}
    catch {return false;}
  }
  $effect(()=>{
    void summary.at;
    up=ready=undefined;
    let active=true;
    void Promise.all([check("/healthz"),check("/readyz")]).then(([alive,connected])=>{
      if (active) {up=alive;ready=connected;}
    });
    return ()=>{active=false;};
  });
</script>
<div class="op-heading"><div><h1>Instance</h1><p>Live checks and the configuration loaded at startup.</p></div></div>
<div class="op-grid">
  <section class="op-panel">
    <div class="op-panel-head"><h2><HeartPulse size={19}/>Health</h2></div>
    <dl class="op-details">
      <div><dt>Process</dt><dd><span class={["op-status",{good:up,warn:up===false}]}>{up===undefined?"Checking":up?"Running":"Unreachable"}</span></dd></div>
      <div><dt>Storage</dt><dd><span class={["op-status",{good:ready,warn:ready===false}]}>{ready===undefined?"Checking":ready?"Ready":"Unavailable"}</span></dd></div>
      <div><dt>Background workers</dt><dd>{host.workers?"Enabled":"Disabled"}</dd></div>
      <div><dt>Live connections</dt><dd>{host.connections}</dd></div>
      <div><dt>Started</dt><dd>{timestamp(host.started)}</dd></div>
    </dl>
  </section>
  <section class="op-panel">
    <div class="op-panel-head"><h2><Database size={17}/>Deployment</h2></div>
    <dl class="op-details">
      <div><dt>Version</dt><dd>{host.version}</dd></div>
      <div><dt>Public URL</dt><dd>{host.origin}</dd></div>
      <div><dt>Metadata</dt><dd>{host.backend}{host.pool?" · "+host.pool+" connections max":""}</dd></div>
      <div><dt>Encrypted objects</dt><dd>Local volume</dd></div>
      <div><dt>Default quota</dt><dd>{readable(host.defaultQuota)}</dd></div>
    </dl>
  </section>
</div>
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
    <div><dt>Administrator session</dt><dd>30 min idle · 8 hours maximum</dd></div>
  </dl>
</section>
