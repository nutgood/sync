<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import { ArrowUpRight, Bot, Boxes, Check, ChevronRight, CircleAlert, Gauge, KeyRound, LogOut, MailPlus,
    Fingerprint, Menu, RefreshCw, ScrollText, Server, ShieldCheck, Users, X } from "@lucide/svelte";
  import { AdminApi, errorText, loginOptions, startProvider, type AdminOptions, type Operator, type Section, type Summary } from "./api";
  import Button from "../ui/Button.svelte";
  import IconButton from "../ui/IconButton.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import Overview from "./Overview.svelte";
  import Accounts from "./Accounts.svelte";
  import Account from "./Account.svelte";
  import Namespaces from "./Namespaces.svelte";
  import Invitations from "./Invitations.svelte";
  import AuditLog from "./AuditLog.svelte";
  import Instance from "./Instance.svelte";
  import "./admin.css";

  let {callback}:{callback?:URLSearchParams}=$props();
  let options=$state<AdminOptions>();
  let operator=$state<Operator>();
  let loading=$state(true);
  let redirecting=$state(false);
  const nav = [
    {id:"overview", title:"Overview", icon:Gauge}, {id:"users",title:"Users",icon:Users},
    {id:"services",title:"Service accounts",icon:Bot}, {id:"namespaces",title:"Namespaces",icon:Boxes},
    {id:"invitations",title:"Invitations",icon:MailPlus}, {id:"audit",title:"Audit log",icon:ScrollText},
    {id:"instance",title:"Instance",icon:Server},
  ] as const;
  let route = $state(location.hash.slice(1));
  const parts = $derived(route.split("/"));
  const section: Section = $derived(nav.find(n=>n.id===parts[0])?.id ?? "overview");
  const title = $derived(nav.find(n=>n.id===section)!.title);
  const accountId = $derived((section==="users" || section==="services") && /^[a-f0-9]{64}$/.test(parts[1]??"") ? parts[1] : "");
  let secret = $state("");
  const authenticated = $derived(!!operator);
  let busy = $state(false);
  let mobileNav = $state(false);
  let warning = $state("");
  let toast = $state("");
  let summary = $state.raw<Summary>();
  let toastTimer:ReturnType<typeof setTimeout>;
  let revision = 0;
  const api = new AdminApi(() => logout("Your administrator session expired. Sign in again."));
  const host = location.host;
  // Set for a separate API image and for a private admin hostname.
  const driveURL = document.querySelector<HTMLMetaElement>('meta[name="drive-origin"]')?.content ||
    (import.meta.env.MODE === "admin" ? undefined : "/");
  const controls = $derived({api,summary:summary!,inform,refresh});
  function navigate() {
    route=location.hash.slice(1);
    mobileNav=false;
    window.scrollTo(0,0);
  }
  function inform(message:string) {
    clearTimeout(toastTimer);
    toast=message;
    toastTimer=setTimeout(()=>toast="",3600);
  }
  async function initialize(params?:URLSearchParams) {
    const id=++revision;
    loading=true;
    warning="";
    try {
      if (params) {
        try {
          const ticket=await api.finishProvider(params);
          if (id!==revision) {api.signOut();return;}
          operator=ticket;
          navigate();
          await refresh();
        } catch(e) {if (id===revision) warning=errorText(e);}
      }
      if (!params) {
        const saved=await api.restore();
        if (saved) {
          if (id!==revision) {api.suspend();return;}
          operator=saved;
          await refresh();
        }
      }
      options=await loginOptions();
    } catch(e) {if (!authenticated) warning=errorText(e);}
    finally {loading=false;}
  }
  async function redirect() {
    if (busy || redirecting) return;
    redirecting=true;
    warning=secret="";
    try { await startProvider(); }
    catch(e) {warning=errorText(e);redirecting=false;}
  }
  async function login() {
    if (busy || !secret.trim()) return;
    busy=true;
    warning="";
    const value=secret.trim();
    secret="";
    try {
      const id=++revision;
      const ticket=await api.login(value);
      if (id!==revision) {api.signOut();return;}
      operator=ticket;
      await refresh();
    } catch(e) {warning=errorText(e);}
    finally {busy=false;}
  }
  async function refresh() {
    const id=++revision;
    busy=true;
    warning="";
    try {
      const response=await api.request<Summary>("/summary?refresh=true");
      if (revision===id) summary=response;
    } catch(e) {if (id===revision && authenticated) warning=errorText(e);}
    finally {if (revision===id) busy=false;}
  }
  function logout(reason="") {
    ++revision;
    api.signOut();
    summary=undefined;
    secret="";
    warning=reason;
    toast="";
    mobileNav=false;
    operator=undefined;
    busy=redirecting=false;
  }
  onMount(()=> {
    void initialize(callback);
    const leave=()=> {
      ++revision;
      api.suspend();
      operator=summary=undefined;
      secret="";
    };
    const show=(e:PageTransitionEvent)=>{if(e.persisted) location.reload();};
    window.addEventListener("pagehide",leave);
    window.addEventListener("pageshow",show);
    return () => {
      window.removeEventListener("pagehide",leave);
      window.removeEventListener("pageshow",show);
    };
  });
  onDestroy(()=>clearTimeout(toastTimer));
</script>

<svelte:head><title>{authenticated ? title + " · Sync admin" : "Sync admin"}</title></svelte:head>
<svelte:window onhashchange={navigate} onkeydown={e => { if (e.key==="Escape") mobileNav=false; }}/>

{#snippet brand()}
  <div class="op-brand">
    <span class="op-symbol"><RefreshCw size={21} strokeWidth={2.5}/></span><span>Sync <b>admin</b></span>
  </div>
{/snippet}

{#if !authenticated}
  <main class="op-gate">
    <section class="op-login">
      {@render brand()}
      <div>
        <h1>Administrator sign-in</h1>
        <p>Manage access and storage for <bdi>{host}</bdi>.</p>
      </div>
      {#if warning}<div class="notice error" role="alert">{warning}</div>{/if}
      {#if loading}
        <div role="status" class="op-login-loading"><Spinner/>{callback?"Verifying your identity…":"Checking sign-in options…"}</div>
      {:else if !options}
        <Button onclick={()=>initialize()}>Retry</Button>
      {:else if !options.key && !options.oidc}
        <p>Administration is disabled on this server. Configure an administrator key or OpenID Connect to enable the console.</p>
      {:else}
        <div class="op-methods">
          {#if options.oidc}
            <Button class="primary op-sso" onclick={redirect} disabled={busy||redirecting}>
              {#if redirecting}<Spinner/>Connecting…{:else}<Fingerprint size={18}/><span>Continue with {options.oidc.name}</span><ChevronRight size={16}/>{/if}
            </Button>
          {/if}
          {#if options.key}
            {#if options.oidc}<div class="op-or">or</div>{/if}
            <form onsubmit={e=>{e.preventDefault();void login();}}>
              <label>Administrator key
                <span class="op-key"><KeyRound size={17}/>
                  <input type="password" required autocomplete="off" autocapitalize="off" spellcheck="false" bind:value={secret} disabled={busy||redirecting} placeholder="Enter your private key"/>
                </span>
              </label>
              <Button class={options.oidc?"":"primary"} type="submit" disabled={!secret.trim() || busy || redirecting}>
                {#if busy}<Spinner/>Signing in…{:else}Sign in to admin<ChevronRight size={16}/>{/if}
              </Button>
            </form>
          {/if}
        </div>
        <div class="op-hint"><ShieldCheck size={18}/><span>{options.oidc?"Only authorized administrators can sign in.":"Use the key configured on this server."} Your admin session stays in this tab and ends after 30 minutes of inactivity.</span></div>
      {/if}
    </section>
    {#if driveURL}<a class="op-back" href={driveURL}>Open Drive <ArrowUpRight size={14}/></a>{/if}
  </main>
{:else}
  <div class="console">
    {#if mobileNav}<button class="op-shade" onclick={() => mobileNav=false} aria-label="Close navigation"></button>{/if}
    <aside class={["op-side",{expanded:mobileNav}]}>
      <div class="op-flex">{@render brand()}<IconButton class="op-mobile" label="Hide menu" onclick={()=>mobileNav=false}><X size={19}/></IconButton></div>
      <nav aria-label="Administration">
        {#each nav as link}
          {const Icon=$derived(link.icon)}
          {#if link.id==="audit"}<div class="op-divider"></div>{/if}
          <a href={"#"+link.id} aria-current={section===link.id?"page":undefined} onclick={()=>mobileNav=false}>
            <Icon size={18}/>{link.title}
          </a>
        {/each}
      </nav>
      <footer>
        <a class="op-server" href="#instance" onclick={()=>mobileNav=false}>
          <span class={["op-dot",{unknown:!summary||!!warning}]}></span><div><strong>{host}</strong><span>{summary?.host.backend ?? "Sync server"}</span></div>
        </a>
        {#if operator?.method==="oidc"}
          <div class="op-operator"><ShieldCheck size={16}/><div><strong><bdi>{operator.operator.split(" · OIDC ")[0]}</bdi></strong><span>{options?.oidc?.name ?? "OpenID Connect"}</span></div></div>
        {/if}
        <button onclick={() => logout()}><LogOut size={17}/>Sign out</button>
      </footer>
    </aside>
    <main class="op-content">
      <header class="op-top">
        <IconButton class="op-mobile" label="Show menu" onclick={()=>mobileNav=true}><Menu size={19}/></IconButton>
        <div class="op-crumb"><span>Admin</span><ChevronRight size={15}/>
          <a href={"#"+section}>{title}</a>{#if accountId}<ChevronRight size={15}/><span>Details</span>{/if}
        </div>
        <div class="op-tools">
          {#if driveURL}<a href={driveURL} target="_blank" rel="noopener noreferrer">Open Drive<ArrowUpRight size={15}/></a>{/if}
          <IconButton label="Refresh data" disabled={busy} onclick={refresh}><RefreshCw size={17} class={busy?"op-spin":""}/></IconButton>
        </div>
      </header>
      <div class="op-body">
        {#if warning}<div class="op-error" role="alert"><CircleAlert size={18}/>{warning}<Button class="small" onclick={refresh}>Retry</Button></div>{/if}
        {#if summary}
          {#key route}
            {#if accountId}
              <Account {...controls} id={accountId} {section}/>
            {:else if section==="overview"}
              <Overview {summary}/>
            {:else if section==="users" || section==="services"}
              <Accounts {api} {summary} services={section==="services"} namespace={parts[1]??""}/>
            {:else if section==="namespaces"}
              <Namespaces {summary}/>
            {:else if section==="invitations"}
              <Invitations {...controls} create={parts[1]==="new"}/>
            {:else if section==="audit"}
              <AuditLog {api} {summary}/>
            {:else if section==="instance"}
              <Instance {api} {summary} {operator}/>
            {/if}
          {/key}
        {:else if busy}<div class="op-loading"><Spinner/>Reading server data…</div>{/if}
      </div>
    </main>
    {#if toast}<div class="op-toast" role="status"><Check size={16}/>{toast}</div>{/if}
  </div>
{/if}
