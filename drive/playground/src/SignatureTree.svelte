<script lang="ts">
  import {brief} from "./model";
  import type {HashNode,Operation} from "./security";
  let {tree,ops}:{tree:HashNode;ops:Operation[]}=$props();
  let choice=$state.raw<HashNode>();
  let current=$derived(choice??tree);
  let op=$derived(current.children?undefined:ops[current.start]);
  function label(n:HashNode){
    if(!n.children)return (n.start+1)+" · "+ops[n.start].kind;
    return n===tree?"Root":"Actions "+(n.start+1)+"–"+n.end;
  }
  function path(n:HashNode){
    return current.start>=n.start&&current.end<=n.end;
  }
</script>

{#snippet branch(n:HashNode,side?:number)}
  <div class={["branch",{left:side===0,right:side===1,lit:path(n)}]} style:--count={n.end-n.start}>
    {#if n.children}
      <div class="twigs">
        {@render branch(n.children[0],0)}
        {@render branch(n.children[1],1)}
      </div>
    {/if}
    <button class={{parent:!!n.children}} aria-pressed={current===n} onclick={()=>choice=n}>
      <span>{label(n)}</span><code>{brief(n.hash,6)}</code>
    </button>
  </div>
{/snippet}

<div class="tree">
  <div class="scroll"><div class="trunk">{@render branch(tree)}</div></div>
  <div class="info" aria-live="polite">
    {#if op}
      <p>Action {current.start+1} uses {op.encoded_bytes} bytes. The device takes a hash of the whole action. That includes {op.payload_bytes} bytes for the contents.</p>
    {:else if current.children}
      <p>Sync joins the two hashes above in order. It takes a hash of the result.{current===tree?" The device signs this root with the rest of the batch details.":""}</p>
    {/if}
    <code>{current.hash}</code>
  </div>
  <p>Select a box to see its full hash and the path to the root.</p>
</div>

<style>
  .tree{min-width:0;font-size:12px;color:var(--secondary)}
  .tree p{font-size:inherit;line-height:1.55}
  .trunk{display:flex;padding:5px 0;min-width:min-content;justify-content:center}
  .scroll{overflow:auto}
  .branch{display:flex;align-items:center;justify-content:end;flex-direction:column;position:relative;flex:var(--count) 0 auto;max-width:calc(150px * var(--count));min-width:calc(71px * var(--count));--line:#d3d5e8}
  .lit{--line:#765cd9}
  .left,.right{padding-bottom:11px}
  .left:after,.right:after{content:"";position:absolute;bottom:0;width:50%;height:10px;border-bottom:1.5px solid var(--line)}
  .left:after{left:50%;border-left:1.5px solid var(--line);border-bottom-left-radius:6px}
  .right:after{right:50%;border-right:1.5px solid var(--line);border-bottom-right-radius:6px}
  .twigs{display:flex;width:100%}
  button{position:relative;background:#f1f4fb;border-radius:8px;border:1px solid #e2e6f4;font-size:11px;color:#424c68;display:grid;padding:5px 4px;line-height:1.4;gap:1px;text-align:center;min-width:65px}
  .parent{margin-top:10px;padding-inline:12px}
  .parent:before{content:"";position:absolute;inset:-12px 50% auto;height:12px;border-left:1.5px solid var(--line)}
  button:hover,.lit>button{border-color:#977ef2;color:#5731bb;background:#f3f0ff}
  button[aria-pressed=true]{color:white;background:#6043ce;border-color:#6043ce}
  button span{font-weight:590}
  .info{margin:6px 0;padding:9px 10px;border-radius:8px;background:var(--dim);color:#485270}
  .info code{display:block;overflow-wrap:anywhere;color:#5744ad;font-size:11px;margin-top:5px;user-select:all}
</style>
