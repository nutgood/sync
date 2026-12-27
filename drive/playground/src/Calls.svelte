<script lang="ts">
  import {ArrowUpRight,BookOpen,Info} from "@lucide/svelte";
  import {match, type Lab} from "./lab.svelte";
  import {label, quantity} from "./model";
  import {byPurpose,contextLabel,countCalls,operations,primitives} from "./calls";
  import {useDictionary} from "./guide/dictionary";
  import Derivation from "./Derivation.svelte";
  import CallBars from "./CallBars.svelte";
  import Source from "./Source.svelte";

  let {lab}:{lab:Lab}=$props();
  const define=useDictionary();
  let events=$derived(lab.activeRun.events);
  let through=$derived(lab.end?Infinity:lab.frame?.end??0);
  let completed=$derived(events.filter(e=>e.crypto&&e.crypto.through<=through));
  let filter=$derived(completed.find(e=>e.id===lab.countEvent));
  let counts=$derived(countCalls(filter?[filter]:completed));
  let rows=$derived(primitives.map(op=>counts[op]));
  let selected=$derived(lab.primitive??rows.find(row=>row.calls.length)?.op??"seal");
  let item=$derived(operations[selected]);
  let result=$derived(counts[selected]);
  let contexts=$derived([...new Set(result.calls.map(c=>c.context))]);
  function narrow(id:number){
    lab.countEvent=id || undefined;
    lab.primitive=undefined;
  }
</script>

<div class="measurements">
  <div class="row between">
    <h3>Which functions ran?</h3>
    <label class="row small">Show
      <select aria-label="Filter encryption calls" value={filter?.id??0} onchange={e=>narrow(Number(e.currentTarget.value))}>
        <option value={0}>All commands and requests</option>
        {#each completed as e}
          <option value={e.id}>#{e.id} · {e.kind==="request"?"HTTP server":e.device} · {match(e)??label(e)}</option>
        {/each}
      </select>
    </label>
  </div>
  <p>Each number counts calls to one function. The first column covers work in the command itself. The second covers work the server does when it handles a request. Select a row for the details.</p>
  {#if !completed.length}
    <div class="tip">No counts here yet. Move ahead in the replay or choose a step that saves a file.</div>
  {:else}
    <div class="compare">
      <CallBars {rows} {selected} choose={op=>lab.primitive=op}/>
      <article>
        <div class="row between">
          <h3>{item.title}</h3><code>{item.code}</code>
        </div>
        <div class="algorithm">{item.algorithm}</div>
        <p>{item.text}</p>
        <p>{item.note}</p>
        <div class="row">
          <button class="text-btn" onclick={()=>define(item.term)}><BookOpen size={14}/>{item.term}</button>
          <Source topic={item.source} title={item.algorithm}/>
        </div>
        <div class="row between">
          <h4>{quantity(result.command+result.http,"call")}</h4>
          {#if contexts.some(Boolean)}
            <button class="text-btn" onclick={()=>define("Purpose label")}>What is a purpose label?</button>
          {/if}
        </div>
        <div class="events">
          {#each result.calls as call}
            <button onclick={()=>lab.locate(call.event.id)}>
              <code>#{call.event.id}</code>
              <div>
                <div>{call.event.kind==="request"?"HTTP server":call.event.device} · {match(call.event)??label(call.event)}</div>
                {#if call.context}
                  <code title={contextLabel(call.context)}>{call.context}</code>
                {/if}
              </div>
              <b>×{call.count}</b><ArrowUpRight size={13}/>
            </button>
          {:else}
            <div class="hint">No recorded calls to this function in this selection.</div>
          {/each}
        </div>
      </article>
    </div>
    {#if selected==="derive"}
      <details class="fold">
        <summary>How did Sync make these keys?</summary>
        <p>Pick a starting secret to see which jobs use it. The page shows the names of the inputs. Each count tells you how often the function ran. A device can make the same key more than once.</p>
        <Derivation counts={byPurpose(result)}/>
      </details>
    {/if}
  {/if}
  <details>
    <summary><Info size={14}/>What do the counts leave out?</summary>
    <p>The guide counts calls to selected functions in the Sync library. It leaves out separate background tasks and work the page does to draw the database. Calls appear when a command or request finishes. A count does not tell you how long the work took.</p>
    <p>Commands can use more than one client. A command for an administrator can also work directly with the server. Use the list above to pick one command or request. The counts cover all spaces it used.</p>
  </details>
</div>

<style>
  .measurements{display:grid;gap:12px;container-type:inline-size}
  h3{font-size:15px;line-height:1.35}
  h4{font-size:13px;margin:0}
  select{max-width:min(455px,76cqi);text-overflow:ellipsis}
  p{color:var(--secondary);font-size:13px;line-height:1.52;margin:0;max-width:97ch}
  .compare{display:grid;grid-template-columns:minmax(0,.92fr) minmax(0,1.1fr);gap:20px;align-items:start}
  article{min-width:0;padding:16px;border:1px solid var(--border);border-radius:14px;display:grid;gap:10px}
  article>.row:first-child code{font-weight:580;color:#5636be;background:#f3f0ff;padding:4px 8px;border-radius:6px}
  .algorithm{font-size:12px;color:#684cc9;font-weight:550}
  .events{max-height:168px;overflow:auto}
  .events button{display:grid;align-items:center;grid-template-columns:auto 1fr auto auto;gap:11px;min-height:38px;padding:8px;text-align:left;width:100%;font-size:12px;border-top:1px solid var(--border)}
  .events button:hover{background:#f5f4ff}
  .events button>div{overflow-wrap:anywhere;line-height:1.4}
  code{font-size:11px;color:var(--secondary)}
  summary{font-size:12px;color:var(--primary);cursor:pointer}
  summary :global(svg){display:inline;vertical-align:-2px;margin-right:3px}
  details p{margin-top:9px}
  @container (max-width:735px){
    .compare{grid-template-columns:100%;gap:11px}
    article{padding:12px}
  }
</style>
