<script lang="ts">
  import { ArrowRight, Boxes, ChevronRight, Database, HardDrive, Link2, MailPlus, Users } from "@lucide/svelte";
  import { binarySize } from "../common";
  import { count, palette, describe, timestamp, type Summary } from "./api";
  import Avatar from "./Avatar.svelte";
  let {summary}:{summary:Summary}=$props();
  const totals = $derived(summary.totals);
  const cards=$derived([
    {label:"Users",value:count(totals.people),note:count(totals.sessions)+" active session"+(totals.sessions===1?"":"s"),icon:Users,href:"#users"},
    {label:"Storage used",value:binarySize(totals.stored),note:binarySize(totals.reserved)+" reserved",icon:HardDrive,href:"#namespaces"},
    {label:"Namespaces",value:count(totals.namespaces),note:count(totals.spaces)+" owned space"+(totals.spaces===1?"":"s"),icon:Boxes,href:"#namespaces"},
    {label:"Service accounts",value:count(totals.services),note:"Managed by users",icon:Link2,href:"#services"},
  ]);
  const slices = $derived.by(()=>{
    const list=Object.entries(summary.namespaces).map(([name,n])=>({name,bytes:n.used})).sort((a,b)=>b.bytes-a.bytes);
    const top=list.length>6?[...list.slice(0,5),{name:"Other namespaces",bytes:list.slice(5).reduce((sum,n)=>sum+n.bytes,0)}]:list;
    const total=top.reduce((sum,s)=>sum+s.bytes,0);
    let offset=0;
    return top.map((n,i)=>{
      const start=offset;
      const size=total?n.bytes/total*100:0;
      offset+=size;
      return {...n,start,size,color:palette[i]};
    });
  });
</script>

<div class="op-heading">
  <div><h1>Overview</h1><p>Accounts, storage and activity on this server.</p></div>
  <a class="button primary" href="#invitations/new"><MailPlus size={17}/>Invite user</a>
</div>
<div class="op-cards">
  {#each cards as card,i}
    {const Icon=$derived(card.icon)}
    <a class="op-card" href={card.href}>
      <div class="op-flex"><strong>{card.label}</strong><span class={["op-card-icon","tone-"+i]}><Icon size={17}/></span></div>
      <div class="op-number">{card.value}</div><p>{card.note}</p>
    </a>
  {/each}
</div>

<div class="op-grid">
  <section class="op-panel">
    <div class="op-panel-head"><h2>Storage by namespace</h2><a href="#namespaces">View all<ArrowRight size={14}/></a></div>
    {#if slices.length}
      <div class="op-storage">
        <div class="op-ring">
          <svg viewBox="0 0 120 120" role="img" aria-label="Share of encrypted storage by namespace">
            <circle cx="60" cy="60" r="50" fill="none" stroke="#eef1f7" stroke-width="13"/>
            {#each slices as slice}
              {#if slice.size}
                <circle cx="60" cy="60" r="50" fill="none" stroke={slice.color} stroke-width="13" pathLength="100"
                  stroke-dasharray={slice.size+" "+(100-slice.size)} stroke-dashoffset={-slice.start} transform="rotate(-90 60 60)">
                  <title>{slice.name} · {binarySize(slice.bytes)}</title>
                </circle>
              {/if}
            {/each}
          </svg>
          <div><strong>{binarySize(totals.stored)}</strong><span>Total used</span></div>
        </div>
        <div class="op-legend">
          {#each slices as slice}
            <div><svg width="10" height="10" aria-hidden="true"><circle cx="5" cy="5" r="5" fill={slice.color}/></svg>
              <span>{slice.name}</span><strong>{binarySize(slice.bytes)}</strong>
            </div>
          {/each}
        </div>
      </div>
    {:else}<div class="op-empty"><Database size={23}/>Storage will appear after the first sync.</div>{/if}
  </section>
  <section class="op-panel">
    <div class="op-panel-head"><h2>Storage by user</h2><a href="#users">All users<ArrowRight size={14}/></a></div>
    <div class="op-ranking">
      {#each summary.largest as user (user.id)}
        <a href={"#users/"+user.id}>
          <Avatar {user}/>
          <div class="op-grow"><strong><bdi>{user.name}</bdi></strong><span>{user.emailUnverified?"Unverified email · ":""}{user.namespaces} namespace{user.namespaces===1?"":"s"}</span></div>
          <strong>{binarySize(user.stored)}</strong><ChevronRight size={15}/>
        </a>
      {:else}<div class="op-empty"><Users size={25}/>Create a one-use invitation to get started.</div>{/each}
    </div>
  </section>
</div>

<section class="op-panel">
  <div class="op-panel-head"><h2>Recent activity</h2><a href="#audit">Audit log<ArrowRight size={14}/></a></div>
  <div class="op-history">
    {#each summary.audit.slice(0,4) as event (event.id)}
      <div>
        <span class="op-event-dot"></span>
        <div class="op-grow"><strong>{event.action}</strong><span>{describe(event)}</span></div>
        <time>{timestamp(event.at)}</time>
      </div>
    {:else}<div class="op-empty">No administrator actions yet.</div>{/each}
  </div>
</section>
