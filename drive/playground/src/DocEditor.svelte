<script lang="ts">
  import { Laptop, Smartphone, Send, Bold, Italic, Underline, Code, Highlighter, X, MapPin, MousePointer2, Undo2, Trash2, Tag, Plus } from "@lucide/svelte";
  import {onDestroy} from "svelte";
  import type {Lab} from "./lab.svelte";
  import {brief,type RichDoc,type Vector} from "./model";
  import Rich from "./Rich.svelte";
  let {lab,device,doc}:{lab:Lab;device:number;doc:RichDoc}=$props();
  let client=$derived(lab.current!.devices[device]);
  let name=$derived(client.label);
  let peer=$derived(doc.peers[0]);
  let label=$derived(lab.current!.devices.find(d=>d.id===peer?.device)?.label??"Peer");
  let draft=$state<{value:string;base:Vector}>();
  let text=$derived(draft?.value??doc.text);
  let editor:HTMLTextAreaElement;
  let field=$state("location");
  let value=$state("Lake Travis");
  let newItem=$state("Pack snacks");
  let from=$state(0),to=$state(0);
  const styles=[["bold",Bold],["italic",Italic],["underline",Underline],["code",Code],["highlight",Highlighter]] as const;
  let lengths=$derived(doc.content.runs.map(r=>Array.from(r.text).length));
  let hasSelection=$derived(!draft&&from!==to&&Math.max(from,to)<=lengths.reduce((n,l)=>n+l,0));
  let announce=0;
  let publish=$state(true);
  let fresh=$derived(!draft||JSON.stringify(draft.base)===JSON.stringify(doc.content.frontier));
  function selection(){
    const start=Array.from(editor.value.slice(0,editor.selectionStart)).length;
    const end=Array.from(editor.value.slice(0,editor.selectionEnd)).length;
    const reverse=editor.selectionDirection==="backward";
    from=reverse?end:start;
    to=reverse?start:end;
    clearTimeout(announce);
    if(!draft&&publish&&client.realtime)announce=window.setTimeout(()=>{
      if(!draft&&client.realtime&&lab.scene==="documents"&&publish)void publishCursor();
    },140);
  }
  function publishCursor(leave=false){
    return lab.cursorUpdate({op:"doc-cursor",device,anchor:from,focus:to,text:doc.text,leave});
  }
  onDestroy(()=>clearTimeout(announce));
  function active(style:string){
    if(!hasSelection)return false;
    let start=0;
    return doc.content.runs.every((run,i)=>{
      const before=start;start+=lengths[i];
      return start<=Math.min(from,to)||before>=Math.max(from,to)||run.styles.includes(style);
    });
  }
  async function editTitle(title:string,edits:Record<string,unknown>[]){
    await lab.mutate(title+" on "+name,{op:"doc-change",device,base:doc.content.frontier,edits});
  }
  function toggle(style:string){
    void editTitle("Toggle "+style,[{op:"format",style,start:Math.min(from,to),end:Math.max(from,to),enabled:!active(style)}]);
  }
  async function save(){
    if(!draft)return;
    const result=await lab.mutate("Edit document on "+name,{op:"doc-edit",device,text:draft.value,base:draft.base});
    if(result)draft=undefined;
  }
</script>

<section class="boxed stack">
  <div class="row between">
    <div class="row small">{#if device}<Smartphone size={16}/>{:else}<Laptop size={16}/>{/if}
      <h3>{name}</h3><span class={["badge",{gray:!client.online}]}>{client.realtime?"Live":client.online?"Online":"Offline"}</span>
    </div>
    {#if peer}<span class="remote"><MousePointer2 size={13}/>{label} · {peer.focus==null?"viewing":peer.anchor===peer.focus?"cursor "+peer.focus:"selection "+peer.anchor+"–"+peer.focus}</span>{/if}
  </div>
  <Rich content={doc.content} {peer} peerLabel={label}/>
  <div class="format">
    {#each styles as [style,Icon]}
      <button class="icon" disabled={!hasSelection} title={"Toggle "+style} aria-label={name+" "+style} aria-pressed={active(style)} onclick={()=>toggle(style)}><Icon size={14}/></button>
    {/each}
    <span class="muted">{draft?"Unsaved text":hasSelection?"Selection "+from+"–"+to:"Select text to style"}</span>
  </div>
  <textarea aria-label={name+" document"} rows={3} value={text} maxlength={8192} bind:this={editor}
    oninput={e=>{draft={value:e.currentTarget.value,base:draft?.base??doc.content.frontier};clearTimeout(announce)}}
    onselect={selection} onkeyup={selection} onclick={selection}></textarea>
  {#if !fresh}<div class="tip warn">New edits arrived. Saving merges your draft with them.</div>{/if}
  <div class="row small">
    <button class="btn primary compact" aria-label={"Save "+name+" document"} disabled={!draft} onclick={save}><Send size={13}/>{client.online&&lab.auto?"Save & sync":"Save locally"}</button>
    {#if draft}<button class="text-btn" onclick={()=>draft=undefined}><Undo2 size={13}/>Discard draft</button>{/if}
    {#if client.realtime}
      <label class="row small"><input type="checkbox" bind:checked={publish} onchange={e=>{if(!e.currentTarget.checked)void publishCursor(true)}}/>Share cursor</label>
      <button class="text-btn" aria-label={name+" send selection"} disabled={!publish||!!draft} onclick={()=>publishCursor()}>Send selection</button>
    {/if}
  </div>
  <div class="structured">
    {#each Object.entries(doc.content.fields) as [key,v]}<div class="row small"><Tag size={13}/><strong>{key}</strong><span class="grow">{v}</span><button class="icon" aria-label={"Remove "+key+" on "+name} onclick={()=>editTitle("Remove field",[{op:"field",key,value:null}])}><X size={13}/></button></div>{/each}
    {#each doc.content.items as item,i}<div class="row small"><span>{i+1}.</span><span class="grow">{item}</span><button class="icon" aria-label={"Remove item "+(i+1)+" on "+name} onclick={()=>editTitle("Remove item",[{op:"deleteItem",at:i}])}><X size={13}/></button></div>{/each}
  </div>
  <details class="fold">
    <summary>{name} fields & list</summary>
    <div class="stack">
      <div class="row bottom">
        <label class="control grow">Field<input bind:value={field} maxlength={96}/></label>
        <label class="control grow">Value<input bind:value={value} maxlength={384}/></label>
        <button class="btn compact" disabled={!field.trim()} onclick={()=>editTitle("Set field",[{op:"field",key:field.trim(),value}])}>Set field</button>
      </div>
      <div class="row bottom">
        <label class="control grow">New list item<input bind:value={newItem} maxlength={384}/></label>
        <button class="btn compact" disabled={!newItem.trim()} onclick={()=>editTitle("Add item",[{op:"insertItem",at:doc.content.items.length,value:newItem}])}><Plus size={14}/> Add item</button>
      </div>
    </div>
  </details>
  <div class="row small">
    <span class="muted" title="Exclusive edit counters for each peer">Version vector</span>
    {#each Object.entries(doc.content.frontier) as [id,n]}
      <span class="vector" title={id}><code>{brief(id,5)}</code> <b>{n}</b></span>
    {:else}<span class="muted">Empty</span>{/each}
  </div>
</section>

<style>
 .stack{gap:10px}
 .format,.remote,.vector{display:flex;align-items:center;gap:4px}
 .format{flex-wrap:wrap;padding-top:5px;border-top:1px solid var(--border);margin-bottom:-6px}
 .format span{font-size:11px;padding-left:4px}
 .icon{width:25px;height:25px}
 .icon[aria-pressed=true]{background:#ece8ff;color:var(--primary)}
 .remote{font-size:12px;color:#156bbb}
 .structured{font-size:12.5px;color:#555f7e;overflow-wrap:anywhere}
 .structured:empty{display:none}
 .vector{gap:5px;background:#e9e9f8;color:#515582;font-size:11px;line-height:1.5;border-radius:5px;padding:2px 6px}
 .vector b{color:var(--primary);font-variant-numeric:tabular-nums}
 textarea{width:100%;line-height:1.55;resize:vertical;min-height:72px}
</style>
