<script lang="ts">
  import {tick} from "svelte";
  import {useKeyMap} from "./dictionary";
  import {KeyRound,ArrowRight,ArrowUpRight,ArrowDown,ArrowLeft,Check,ChevronDown,ChevronUp,RotateCcw,Database,FileText,Lightbulb,CircleAlert,FlaskConical,BookOpen} from "@lucide/svelte";
  import {type Course,lessons} from "./course.svelte";
  import Notices from "../Notices.svelte";
  import Network from "../Network.svelte";
  import Source from "../Source.svelte";
  import Picture from "./Picture.svelte";
  import Inspector from "../Inspector.svelte";
  import {client,request,table} from "./lesson";
  import {quantity} from "../model";
  let {course:c,next,explore}:{course:Course;next:(id:string)=>void;explore:(id:string)=>void}=$props();
  const openMap=useKeyMap();
  let lab=$derived(c.lab);
  let lesson=$derived(c.lesson);
  let step=$derived(c.step);
  let result=$derived(c.result);
  let focus=$derived(c.focused);
  const sourcesByStep:Record<string,string[]>={
    trash:["trash"],homes:["home","POST /v1/me/homes","POST /v1/me/plaintext"],
    "key-jobs":["primitives","keys","reuse","reuse","file-parts"],
    padding:["framing","padding","framing","framing"],
    envelope:["envelope","envelope","encryption","labels"],
    "server-view":["labels","labels","labels","POST /v1/spaces/{space_id}/chunks/read","pin"],
    encryption:["keys","encrypted-changes","file-parts","signatures"],
    signatures:["signatures","POST /v1/spaces/{space_id}/log","hashes","signatures","hashes"],
    "one-save":["counter","manifest","signatures","keys","file-parts"],
    sessions:["authentication","POST /v1/sessions/{session_id}/prove","authentication","GET /v1/realtime"],
    "file-keys":["key-agreement","wrapping","keys","encrypted-changes","file-parts"],
    "old-drafts":["wrapping","POST /v1/spaces/{space_id}/invites/{invite_id}/accept","file-parts","wrapping","keys"],
    sharing:["POST /v1/keyring","POST /v1/spaces/{space_id}/invites/{invite_id}/send","POST /v1/invites/{invite_id}/accept","keys","POST /v1/keyring"],
    "inside-a-key":["key-agreement","key-agreement","wrapping","signatures","wrapping"],
    "check-an-invite":["invitation","invite-secret","safety","invitation"],
    removal:["rotation","POST /v1/keyring","file-parts","rotation","rotation","reuse"],
    pairing:["keys","authentication","POST /v1/enrollments","wrapping","POST /v1/accounts/{account_id}/chain"],
    "large-files":["file-parts","POST /v1/spaces/{space_id}/manifests/edges","POST /v1/spaces/{space_id}/chunks/read","file-parts"],
    previews:["previews","POST /v1/spaces/{space_id}/derived/{tag}/{version}/{slot}/log","previews","previews","previews"],
    delivery:["feed"],albums:["albums"],streams:["streams"],views:["views","views","fields","views","views"],
    limits:["quota","quota","quota","POST /v1/spaces/{space_id}/reservations","outbox"],
    checkpoints:["tree","checkpoint","checkpoint","truncation","truncation","checkpoint"],
    sqlite:["sqlite","sqlite","sqlite","sqlite","sqlite","sql-history"],
    documents:["documents","documents","documents","documents","tags"],
    cursors:["selections","selections","live","hashes"],
    recovery:["recovery"],services:["services"],links:["links"]
  };
  let topics=$derived(sourcesByStep[lesson.id]);
  let source=$derived(topics?.[c.page]??topics?.[0]);
  let stats=$derived(focus?[quantity(focus.events.filter(e=>e.kind==="request").length,"request"),
    quantity(focus.events.filter(e=>e.kind==="tx").length,"transaction")].join(" · "):"");
  let lessonTop:HTMLElement;
  let contents:HTMLElement;
  $effect(()=>{
    // Scroll only the lesson list. Changing chapters must not take the
    // document away from its heading, even on a phone with a hidden menu.
    if(!lesson||(!c.menu&&innerWidth<=950))return;
    void tick().then(()=>{
      const button=contents?.querySelector<HTMLElement>("[aria-current=page]");
      if(!button)return;
      const parent=contents.getBoundingClientRect();
      const rect=button.getBoundingClientRect();
      if(rect.top<parent.top||rect.bottom>parent.bottom){
        contents.scrollTop+=rect.top-parent.top-parent.height/2+rect.height/2;
      }
    });
  });
  let board=$state<HTMLElement>();
  let inspector=$state<HTMLDivElement>();
  function inspectActor(i:number){
    if(i===-1&&!lesson.actors)return c.inspect(table("space_head",focus!.state.home));
    if(!lesson.actors)return c.inspect(client);
    const device=lesson.actors[i===0?0:1];
    if(i===-1)return c.inspect(table("account"));
    const e=focus?.events.find(e=>e.kind==="request"&&e.device===device);
    if(e)return c.inspect(request(e));
    const actor=focus?.state.devices.find(d=>d.label===device);
    return c.inspect(actor?client:table("chain"));
  }
  async function act(){
    await c.act();
    await tick();
    if(!c.issue&&board&&board.getBoundingClientRect().bottom>innerHeight-24)board.scrollIntoView({block:"start"});
  }
  async function toggle(){
    c.expanded=!c.expanded;
    if(!c.expanded){c.focus();return}
    await tick();
    inspector?.scrollIntoView({block:"start"});
  }
  function top(){
    c.focus();
    lessonTop?.scrollIntoView({block:"start"});
  }
</script>

<div class="body learning">
  {#if c.menu}<button class="shade" aria-label="Close lesson list" onclick={()=>c.menu=false}></button>{/if}
  <aside class={{visible:c.menu}}>
    <div class="progress">
      <div class="row between"><span>Lessons</span><span>{c.completed.length} of {lessons.length} done</span></div>
      <div class="bar"><span style:width={100*c.completed.length/lessons.length+"%"}></span></div>
    </div>
    <button class="map-link" onclick={openMap}>
      <KeyRound size={16}/>Key map<ArrowUpRight size={14}/>
    </button>
    <div class="contents" bind:this={contents}>
      <nav aria-label="Lessons">
        {#each lessons as item,i}
          {#if item.group}<div class="kicker">{item.group}</div>{/if}
          <button aria-current={item===lesson?"page":undefined} class={{active:item===lesson,done:c.completed.includes(item.id)}} onclick={()=>next(item.id)}>
            <span class="number">{#if c.completed.includes(item.id)}<Check size={13} strokeWidth={2.5}/>{:else}{i+1}{/if}</span>{item.short}
          </button>
        {/each}
      </nav>
      <p class="footnote">Each lesson starts with fresh data. Reloading the page clears your work.</p>
      <Notices/>
    </div>
  </aside>
  <main inert={c.menu}>
    <div class="workspace">
      <div class="intro" bind:this={lessonTop}>
        <div><div class="eyebrow">Lesson {c.which+1} of {lessons.length}</div>
          <h1>{lesson.title}</h1><p>{lesson.lead}</p>
          {#if lesson.opening}<p>{lesson.opening}</p>{/if}
        </div>
        <button class="btn" onclick={()=>explore(lesson.scene)}><FlaskConical size={15}/>Try in playground</button>
      </div>
      {#if lab.failure}
        <div class="loader"><CircleAlert/><h2>Sync could not start</h2><p>{lab.failure}</p>
          <button class="btn primary" onclick={()=>c.start(lesson.id)}>Try again</button></div>
      {:else if lab.ready&&lab.shown&&result&&focus}
        <section class="card experiment">
          <Network {lab} lesson={{status:result.status,run:c.page,actors:lesson.actors,focused:!c.inspecting}} inspect={inspectActor}/>
          <div class="path" role="group" aria-label="Lesson steps">
            {#each lesson.steps as item,i}
              <button class={{current:i===c.page,passed:i<c.page}} aria-current={i===c.page?"step":undefined}
                disabled={i>c.records.length||!!lab.busy} onclick={()=>c.review(i)}>
                <span class="number">{#if i<c.page}<Check size={13} strokeWidth={2.6}/>{:else}{i+1}{/if}</span>
                <span>{item.label}</span>
              </button>
              {#if i<lesson.steps.length-1}<i class={{passed:i<c.page}}></i>{/if}
            {/each}
          </div>
          <div class="board" bind:this={board}>
            <section class="proof" aria-live="polite" aria-atomic="true">
              {#key result}
                <div class="eyebrow">
                  {#if c.page}<span class="tick"><Check size={12} strokeWidth={3}/></span> What happened · {lesson.steps[c.page-1].label}
                  {:else}<Lightbulb size={15}/> Before you start{/if}
                </div>
                <h2>{result.title}</h2>
                {#each result.text.split("\n\n") as paragraph}<p>{paragraph}</p>{/each}
                {#if result.picture}<Picture picture={result.picture} open={target=>c.inspect(target)}/>{/if}
                {#each result.samples??[] as sample}
                  <div class={["sample",{hex:sample.hex}]}><span>{sample.label}</span>{sample.value}</div>
                {/each}
                {#if result.facts?.length}
                  <div class="facts">
                    {#each result.facts as f}
                      {#snippet details()}
                        <span>{f.label}</span><div class="measure">{#if f.before!=null}<span>{f.before}</span><ArrowRight size={13}/>{/if}{f.value}</div>
                      {/snippet}
                      {#if f.target}
                        <button onclick={()=>c.inspect(f.target!)}>{@render details()}<ArrowUpRight size={13}/></button>
                      {:else}
                        <div>{@render details()}</div>
                      {/if}
                    {/each}
                  </div>
                {/if}
                {#if result.more}
                  <details class="fold detail">
                    <summary>{result.more[0]}</summary>
                    {#each result.more[1].split("\n\n") as paragraph}<p>{paragraph}</p>{/each}
                  </details>
                {/if}
                {#if source}<Source topic={source} title={source.includes(" /")?source:lesson.title}/>{/if}
                {#if result.links?.length}
                  <div class="row links">{#each result.links as [label,target]}<button class="text-btn" onclick={()=>c.inspect(target)}>{label}<ArrowDown size={13}/></button>{/each}</div>
                {/if}
              {/key}
            </section>
            <section class="task">
              {#if c.issue}
                <div role="alert" class="stack">
                  <h2>This step stopped</h2>
                  <p>{c.issue}</p>
                  <p>Restart this lesson to try again. Your playground will stay open.</p>
                  <button class="btn" onclick={()=>c.start(lesson.id)}><RotateCcw size={15}/>Restart this lesson</button>
                </div>
              {:else if c.reviewing}
                <div class="eyebrow">Review · Step {c.page+1}</div>
                <h2>{step.title}</h2>
                {#each step.prompt.split("\n\n") as paragraph}<p>{paragraph}</p>{/each}
                {#if c.records[c.page].input}<div class="sample"><span>Your choice</span>{c.records[c.page].input}</div>{/if}
                <div class="row actions">
                  <button class="btn primary" onclick={()=>c.review(c.page+1)}>See what happened<ArrowRight size={15}/></button>
                  {#if c.records.length>c.page+1}<button class="text-btn" onclick={()=>c.review(c.records.length)}>Skip to latest step</button>{/if}
                </div>
              {:else if step}
                <form onsubmit={e=>{e.preventDefault();void act()}}>
                  <div class="eyebrow">Step {c.page+1} of {lesson.steps.length}</div>
                  <h2>{step.title}</h2>
                  {#each step.prompt.split("\n\n") as paragraph}<p>{paragraph}</p>{/each}
                  {#if step.field}
                    <label class="control">
                      <span class="row small"><FileText size={14}/>{step.field.label}</span>
                      <input bind:value={c.input} maxlength={step.field.max??140} disabled={!!lab.busy} required/>
                    </label>
                  {:else if step.choices}
                    <div class="options" role="group" aria-label={step.title}>
                      {#each step.choices as choice}
                        <button type="button" aria-pressed={choice===c.input} disabled={!!lab.busy} onclick={()=>c.input=choice}><span></span>{choice}</button>
                      {/each}
                    </div>
                  {/if}
                  <div class="row actions">
                    <button class="btn primary" disabled={!c.accessible||!!(step.field||step.choices)&&!c.input.trim()}>
                      {#if lab.busy}<span class="spinner"></span>Working…{:else}{step.button}<ArrowRight size={16}/>{/if}
                    </button>
                    {#if c.page}<button type="button" disabled={!!lab.busy} class="text-btn" onclick={()=>c.review(c.page-1)}><ArrowLeft size={14}/>Back</button>{/if}
                  </div>
                </form>
              {:else}
                <div class="eyebrow complete"><Check size={14} strokeWidth={3}/> Lesson complete</div>
                <h2>{lesson.conclusion??lesson.title}</h2>
                <p>{lesson.takeaway}</p>
                <div class="row actions">
                  {#if c.following}<button class="btn primary" onclick={()=>next(c.following.id)}>Next lesson<ArrowRight size={16}/></button>
                  {:else if c.completed.length<lessons.length}
                    <button class="btn primary" onclick={()=>next(lessons.find(l=>!c.completed.includes(l.id))!.id)}>Next unfinished lesson<ArrowRight size={16}/></button>
                  {:else}
                    <button class="btn primary" onclick={()=>explore(lesson.scene)}>Open playground<ArrowRight size={16}/></button>
                  {/if}
                  <button class="text-btn" onclick={()=>c.review(c.page-1)}><ArrowLeft size={14}/>Review</button>
                </div>
                {#if c.following}<div class="muted">Up next · {c.following.title}</div>{/if}
              {/if}
            </section>
          </div>
        </section>
        <div bind:this={inspector} class="tools">
          <button aria-expanded={c.expanded} class="card inspect" onclick={toggle}>
            <Database size={17}/>
            <span>{c.expanded?"Hide details":"See the database and requests"}</span>
            <span class="muted">{c.expanded?stats:c.page?"Step "+c.page:"How the devices got ready"}</span>
            {#if c.expanded}<ChevronUp size={16}/>{:else}<ChevronDown size={16}/>{/if}
          </button>
          {#if c.expanded}
            <div class="row between hint">
              <p>Move the slider to see earlier changes. This leaves your work in place.</p>
              <button class="text-btn" onclick={top}><BookOpen size={14}/>Back to the lesson</button>
            </div>
            <Inspector {lab} {explore} learning onFocus={()=>c.focus()}/>
          {/if}
        </div>
      {:else}
        <div class="loader" role="status"><span class="spinner"></span><h2>Getting the devices ready…</h2><p>The server and both devices run in this tab.</p></div>
      {/if}
    </div>
  </main>
</div>
<style>
 .learning{--nav:243px}
 .map-link{display:flex;align-items:center;gap:10px;color:#5739c0;background:#f5f3ff;border:1px solid #e7e2ff;font-weight:575;font-size:13px;border-radius:9px;padding:10px 12px;margin:-5px 3px 1px}
 .map-link:hover{background:#ede9ff}
 .map-link :global(svg:last-child){margin-left:auto}
 .learning aside{gap:14px;padding-bottom:0;padding-top:25px}
 .contents{min-height:96px;overflow:auto;overscroll-behavior:contain;scrollbar-width:thin;display:flex;flex-direction:column;gap:14px;margin:0 -14px;padding:0 14px 18px}
 .contents nav{flex:none;padding:3px 0}
 .progress,.map-link{flex:none}
 @media(max-height:460px){
   .learning aside{gap:6px;padding-top:12px}
   .bar{display:none}
   .map-link{padding-block:6px}
 }
 .progress{padding:1px 12px 8px;font-size:13px;font-weight:610}
 .progress span+span{font-size:12px;color:var(--secondary);font-weight:480}
 .bar{height:5px;background:#eaeaf3;border-radius:10px;margin-top:11px}
 .kicker{padding:9px 11px 5px;color:#717a94;font-size:10px;letter-spacing:.08em}
 aside{overscroll-behavior:contain;scrollbar-width:thin;gap:21px}
 nav button{font-size:13px;padding:9px 11px;gap:10px}
 nav .kicker:not(:first-child){margin-top:18px}
 .number,.tick{border-radius:50%;display:inline-grid;place-items:center;flex-shrink:0}
 .number{height:22px;width:22px;background:#f1f2f8;font-size:11.5px;color:#65708c;font-weight:590;font-variant-numeric:tabular-nums}
 .footnote{margin-top:auto;font-size:12px;line-height:1.6;color:var(--secondary);padding:0 10px}
 .active .number,.current .number{background:var(--primary);color:#fff}
 .passed .number,.done .number,.tick{background:#d9f6eb;color:#067e59}
 .done .number :global(svg){color:inherit}
 .workspace{max-width:1160px}
 .intro,.board,.tools{scroll-margin-top:calc(var(--top) + 14px)}
 .intro{gap:18px}.intro p{max-width:90ch;font-size:14px;line-height:1.55}
 .eyebrow{display:flex;align-items:center;gap:6px;color:var(--primary);font-size:12px;font-weight:620;margin-bottom:6px}
 .path,.path button{display:flex;align-items:center;gap:8px}
 .path{padding:14px clamp(16px,3cqw,40px);border-bottom:1px solid var(--border);justify-content:space-between;gap:14px}
 .path button{font-size:13px;font-weight:530;color:#727b96;min-height:31px}
 .path .current{color:var(--primary);font-weight:640}
 .path button:disabled{opacity:.84}
 .path button:enabled:hover{text-decoration:underline;text-underline-offset:4px}
 .path i{flex:1;height:2px;background:#ebeef5;border-radius:3px}
 .path i.passed{background:#ade5d6}
 .board{display:grid;grid-template-columns:1.07fr 1fr}
 @container workspace (min-width:771px){
   .task{align-self:start;position:sticky;top:calc(var(--top) + 4px)}
 }
 .board>section{padding:clamp(20px,2.6cqw,32px);min-width:0}
 h2{font-size:21px;line-height:1.3;text-wrap:pretty}
 .board p{font-size:14px;color:#515b76;line-height:1.63;margin-top:8px;max-width:61ch;text-wrap:pretty}
 .control,.options,.actions{margin-top:20px}
 .control input{height:42px;font-size:14px}
 .control span{font-size:12.5px}
 .options{display:flex;flex-wrap:wrap;gap:9px}
 .options button{display:flex;align-items:center;gap:8px;line-height:1.45;font-size:13px;color:#434966;border:1px solid #d9ddea;border-radius:10px;padding:10px 13px}
 .options button span{border-radius:50%;width:14px;height:14px;border:1.5px solid #9ca4be;flex-shrink:0}
 .options button[aria-pressed="true"]{background:#f4f2ff;border-color:#977ef6;color:#543aca}
 .options button:hover{border-color:#a595ee}
 .options button[aria-pressed="true"] span{border:4px solid var(--primary);background:white}
 .actions{gap:19px}
 .actions .btn.primary{height:41px;padding:0 16px;font-size:14px;gap:13px}
 .actions .text-btn{color:#58627e;font-size:13px}
 .task .muted{margin-top:12px}
 .proof{background:#fbfbff;border-right:1px solid var(--border);border-bottom-left-radius:15px}
 .proof .eyebrow{color:#616b89}
 .tick{width:17px;height:17px}
 .complete{color:#067b5a}
 .facts{display:grid;margin-top:14px}
 .facts>button,.facts>div{display:flex;gap:9px;width:100%;align-items:center;min-width:0;border-top:1px solid #e6e7f1;padding:9px 1px;color:#515b75;font-size:12.5px;line-height:1.45;overflow-wrap:anywhere}
 .facts>button> :global(svg){color:#7b829e}
 .facts>button:hover,.facts>button:hover *{color:var(--primary)}
 .measure{display:flex;gap:9px;align-items:center;justify-content:flex-end;margin-left:auto;font-variant-numeric:tabular-nums;font-weight:610;color:#282f4e}
 .measure span,.measure :global(svg){color:#6a758d;font-weight:470}
 .sample{background:white;white-space:pre-wrap;overflow-wrap:anywhere;font-size:14px;border:1px solid var(--border);border-radius:9px;padding:11px 13px;color:#272e51;margin:13px 0;max-height:142px;overflow:auto}
 .sample span{display:block;font:510 12px/1.5 var(--font);color:#606b82;margin-bottom:4px}
 .sample.hex{font:13px/1.6 var(--mono);background:#f1f0fb;color:#483e86}
 .detail{margin-top:10px}.detail p{font-size:13px}.detail summary{color:#4e4290}
 .links{margin-top:9px;gap:10px 19px}
 .tools{margin-top:17px}
 .inspect{display:flex;align-items:center;gap:10px;padding:16px 22px;border-radius:12px;width:100%;color:#414964;font-size:13px;font-weight:560}
 .inspect:hover{color:var(--primary);border-color:#bdb6ed}
 .inspect .muted{font-weight:450;margin-left:auto}
 .inspect :global(svg:last-child){color:#626c8c}
 .tools .hint{margin:13px 4px}
 @media(max-width:1100px){.learning{--nav:217px}.learning nav button{font-size:12.5px;padding-inline:9px}}
 @container workspace (max-width:770px){
   .intro{gap:12px;flex-wrap:wrap}.board{grid-template-columns:1fr}.board>section{padding:20px}
   .proof{border:0;border-bottom:1px solid var(--border);border-radius:0}
   .path{gap:8px}.path button{font-size:12px;gap:6px}
 }
 @container workspace (max-width:535px){
   .path{gap:3px;padding:11px 8px}.path button{flex-direction:column;gap:4px;flex:1;min-width:0;font-size:11px;text-align:center;min-height:43px}.path i{flex:.32;align-self:flex-start;margin-top:10px}
   .intro .btn{font-size:12px;min-height:35px}.intro p{font-size:13px}
   .board>section{padding:17px}
   .control,.options,.actions{margin-top:14px}
   h2{font-size:19px}
   .inspect{font-size:12px;padding:14px}.inspect .muted{display:none}
   .inspect :global(svg:last-child){margin-left:auto}
   .actions .btn.primary{font-size:13px;gap:6px;padding-inline:12px}
   .options button{font-size:12px;padding:9px}
   .board p{font-size:13.5px}
 }
 @container workspace (max-width:345px){
   .path:has(button:nth-of-type(5)) i{display:none}
   .path{align-items:flex-start}
 }
</style>
