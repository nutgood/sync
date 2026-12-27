<script lang="ts">
  import { Settings2, LockKeyhole, Cable, ChevronDown } from "@lucide/svelte";
  import type { Lab } from "./lab.svelte";
  import DeviceArt from "./DeviceArt.svelte";
  import {total} from "./model";
  let {lab,lesson,inspect}:{lab:Lab;lesson?:{status?:string[];run:number;actors?:[string,string];focused:boolean};inspect?:(i:number)=>void}=$props();
  let current=$derived(lab.current!);
  let state=$derived(lab.shown!);
  let second=$derived(lesson?.actors?(lesson.actors[1]==="Sam"?2:1):(["sharing","references"].includes(lab.scene)&&state.devices[2]?.id?2:1));
  let historical=$derived(!lab.end||lab.index>0);
  let up=$derived(state.up);
  let bytesInServer=$derived(state.objects.reduce((n,r)=>n+r.bytes,0));
  function count(i:number){
    const d=state.devices[i];
    if(!d)return "Pairing…";
    if(d.pending)return d.pending+" pending";
    if(d.blocked)return d.blocked+" blocked";
    const items=d.spaces.flatMap(s=>s.nodes.filter(n=>n.parent&&!n.deleted));
    if(d.realtime)return "Realtime";
    return (items.length===1?"1 item":items.length+" items")+" · "+(d.online?"Online":"Offline");
  }
  function show(i:number){
    if(inspect){inspect(i);return}
    if(historical){lab.go(i===-1?"database":"clients");return}
    if(i===-1){lab.dbView="map";lab.go("database");return}
    if(lab.guided){lab.go("clients");return}
    lab.device=i;lab.modal="device";
  }
</script>

<div class={["stage",{stopped:!up}]}>
  <div class="net-tools">
    <div class="stage-title">
      {#if lesson}<Cable size={14}/> How the devices connect{:else if lab.scene==="spaces"}<Cable size={14}/> Per-space storage{:else if lab.scene==="files"&&lab.selected?.mode==="Plaintext"}<Cable size={14}/> Server-readable{:else}<LockKeyhole size={13}/> End-to-end encrypted{/if}
    </div>
    {#if lesson}<span class="stage-title">{historical?"Earlier step":"In this browser"}</span>{:else if !lab.guided}<button class="tune" onclick={()=>lab.modal="network"}><Settings2 size={15}/> Network <ChevronDown size={13}/></button>{:else}<span class="stage-title">Isolated tour</span>{/if}
  </div>
  <div class="topology">
    {#each [0,second] as client}
      {const d=$derived(state.devices[client]??current.devices[client])}
      {const actor=$derived(lesson?.actors?.[client===0?0:1]??d.label)}
      {const recent=$derived(lesson&&lesson.focused&&lesson.run&&lab.activeRun.events.filter(e=>e.device===actor&&(e.kind==="request"||e.kind==="frame")))}
      {const direction=$derived(recent&&recent.length?(recent.some(e=>e.method==="PUT"||e.method==="POST"&&(e.path?.endsWith("/log")||e.path?.endsWith("/commit"))||e.direction==="up")?"up":"down"):null)}
      {const active=$derived(lab.traffic?.device===actor)}
      <div class={["wire",{right:client!==0,offline:!d.online||!up,flow:active}]} aria-hidden="true">
        <span class="port"></span><span class="port"></span>
        <div class="packet-track">
          {#if active}
            {#key lab.traffic?.id}<i class={["packet",{incoming:lab.traffic?.direction==="down"}]}></i>{/key}
          {:else if d.online&&up}
            <span class="arrows">{direction?(client===0)===(direction==="up")?"→":"←":"⇄"}</span>
            {#if direction}
              {#key lesson?.run}<i class={["packet","once",{incoming:direction==="down"}]}></i>{/key}
            {/if}
          {:else}
            <span class="gap">×</span>
          {/if}
        </div>
      </div>
    {/each}
    {#each [0,-1,second] as i}
      {const isServer=$derived(i===-1)}
      {const name=$derived(isServer?"Sync server":lesson?.actors?.[i===0?0:1]??(state.devices[i]??current.devices[i]).label)}
      {const online=$derived(isServer?up:(state.devices[i]??current.devices[i]).online)}
      <div class={["node",{middle:isServer}]}>
        <button class="art" aria-label={"Inspect "+name} onclick={()=>show(i)} title={isServer?bytesInServer+" stored bytes":"Inspect "+name}>
          <DeviceArt kind={i===0?"laptop":isServer?"server":"phone"} lit={online}/>
        </button>
        <div class="node-title">
          <button onclick={()=>show(i)}>{name}</button>
          {#if !lesson}<button role="switch" aria-checked={online} aria-label={name+" online"} title={online?"Disconnect "+name:"Connect "+name} class={["switch",{on:online}]} disabled={!!lab.busy||lab.guided||historical} onclick={()=>isServer?lab.toggleServer():lab.toggle(i)}><span></span></button>{/if}
        </div>
        <div class={["node-stat",{alert:!online}]}>
          {lesson?.status&&lesson.focused?lesson.status[i===0?0:isServer?1:2]:isServer?up?total(state.tables)+" rows · "+state.objects.length+(state.objects.length===1?" object":" objects"):"Paused":lesson?.actors?"Device":count(i)}
        </div>
      </div>
    {/each}
  </div>
</div>

<style>
  .stage{position:relative;isolation:isolate;color:#fff;background-color:#191d32;background-image:radial-gradient(ellipse at 50% 60%,#27344a8c,transparent 53%),radial-gradient(ellipse at 17% 50%,#372b6545,transparent 31%),radial-gradient(ellipse at 85% 60%,#21427336,transparent 29%);border-radius:15px 15px 0 0;overflow:hidden}
  .stage:before{content:"";position:absolute;inset:0;z-index:-1;background:radial-gradient(#9da9df33 .95px,transparent 1px) center/18px 18px;mask-image:linear-gradient(0deg,#0004,#000 50%,#000a)}
  .net-tools{display:flex;justify-content:space-between;align-items:center;position:absolute;inset:13px 16px auto 20px;z-index:3;pointer-events:none}
  .stage-title,.tune{display:flex;gap:7px;align-items:center;font-size:12px;font-weight:500;color:#c9cce6}
  .tune{color:#f3f2ff;pointer-events:auto;border-radius:8px;background:#ffffff0e;border:1px solid #ffffff21;box-shadow:0 1px 2px #0002;padding:6px 9px}
  .tune:hover{background:#ffffff1c}
  .topology{display:grid;position:relative;grid-template-columns:1fr 1fr 1fr;max-width:1130px;margin:auto;padding:26px 1.4% 21px;--art-height:128px}
  .node{z-index:1;display:flex;align-items:center;justify-content:center;flex-direction:column;pointer-events:none}
  .art{height:var(--art-height);aspect-ratio:200/150;max-width:100%;display:grid;place-items:center;transition:transform .18s;filter:drop-shadow(0 7px 14px #10142877)}
  .art:hover{transform:translateY(-3px)}
  .node button{pointer-events:auto;color:inherit}
  .node-title{display:flex;align-items:center;gap:9px;font-size:15px;font-weight:600;letter-spacing:-.02em;margin-top:10px}
  .node-title button:hover{text-decoration:underline;text-underline-offset:3px}
  .switch{display:flex;align-items:center;justify-content:flex-start;background:#555b74;width:26px;height:15px;border-radius:30px;position:relative;padding:2.5px}
  .switch:after{content:"";position:absolute;inset:-8px -3px}
  .switch span{height:10px;width:10px;border-radius:100%;background:#fff;box-shadow:0 .5px 1px #0002;transition:transform .15s}
  .switch.on{background:#46cea1}.switch.on span{transform:translateX(11px)}
  .switch:hover{filter:brightness(1.18)}
  .node-stat{color:#b4b9d1;font-size:12px;margin-top:5px;font-variant-numeric:tabular-nums}
  .node-stat.alert{color:#ffc998}
  .wire{position:absolute;top:calc(26px + var(--art-height) * .58);left:calc(17.6% + 92px);right:calc(50% + 77px);height:1.5px;background:repeating-linear-gradient(90deg,#aca4ff 0 5px,transparent 5px 10px);color:#bab1ff}
  .wire.right{left:calc(50% + 77px);right:calc(17.6% + 69px);background:repeating-linear-gradient(90deg,#7db7ef 0 5px,transparent 5px 10px);color:#8dc8ff}
  .port{position:absolute;left:-3px;top:-3px;width:7px;height:7px;border-radius:50%;background:currentColor;box-shadow:0 0 10px currentColor}
  .port:nth-child(2){left:auto;right:-3px}
  .packet-track{position:relative;height:100%;display:grid;place-items:center}
  .arrows,.gap{position:absolute;display:grid;place-items:center;font:500 22px/1 var(--font);padding:0 8px;height:24px;background:#1e253d;border-radius:8px}
  .wire.offline{background:repeating-linear-gradient(90deg,#656777 0 4px,transparent 4px 13px);color:#83899c}
  .gap{color:#ffbd9d}
  .packet{position:absolute;width:15px;height:9px;top:-4px;left:0;box-shadow:0 0 14px currentColor;animation:fly .52s ease-in-out infinite;background:currentColor;border-radius:5px}
  .packet.once{animation-iteration-count:2;animation-fill-mode:forwards;animation-duration:.65s;opacity:0}
  .incoming,.right .packet{animation-direction:reverse}.right .incoming{animation-direction:normal}
  @keyframes fly{from{left:-4px;opacity:.45}45%{opacity:1}to{left:calc(100% - 10px);opacity:0}}
  @container workspace (max-width:840px){
    .topology{--art-height:106px;padding-top:42px}
    .wire{top:104px;left:calc(17.6% + 75px);right:calc(50% + 61px)}
    .wire.right{left:calc(50% + 61px);right:calc(17.6% + 53px)}
  }
  @container workspace (max-width:610px){
    .topology{--art-height:clamp(62px,16.5cqw,94px);padding:51px 0 17px}
    .art{width:calc(var(--art-height) * 1.28)}
    .node-title{gap:5px;font-size:12px}.node-stat{font-size:10px}
    .wire{top:calc(51px + var(--art-height) * .58);left:calc(16.66% + var(--art-height) * .64);right:calc(50% + var(--art-height) * .52)}
    .wire.right{left:calc(50% + var(--art-height) * .52);right:calc(16.66% + var(--art-height) * .41)}
    .net-tools{inset:10px 10px auto 12px}.stage-title,.tune{font-size:11px}
    .arrows{display:none}.port{width:4px;height:4px;top:-1.5px;left:-1px}
    .port:nth-child(2){right:-1px}
  }
  @container workspace (max-width:385px){
    .node-stat{font-size:9px;letter-spacing:-.025em}
    .node-title{font-size:11px;gap:3px}
    .stage-title{gap:4px}
    .switch{transform:scale(.85)}
  }
</style>
