<script lang="ts">
  import { FileSpreadsheet, FileText, Presentation } from "@lucide/svelte";
  import { message, type Bridge } from "../bridge";
  import { safeName } from "../model";
  import type { Folder, Item } from "../types";
  import Button from "../ui/Button.svelte";
  import Modal from "../ui/Modal.svelte";
  import { blank, type NewFormat } from "./new";
  import Progress from "./Progress.svelte";
  import type { Runtime } from "./runtime.svelte";

  let {bridge,folder,close,open,runtime}:{bridge:Bridge;folder:Folder;runtime?:Runtime;close:()=>void;open:(file:Item)=>void}=$props();
  const types=[
    {ext:"odt",label:"Document",icon:FileText},
    {ext:"ods",label:"Spreadsheet",icon:FileSpreadsheet},
    {ext:"odp",label:"Presentation",icon:Presentation},
  ] as const;
  let type=$state<NewFormat>("odt");
  let name=$state("");
  let error=$state("");
  let busy=$state(false);

  async function submit(e:SubmitEvent){
    e.preventDefault();
    if(busy) return;
    busy=true;
    try {
      const base=safeName(name.trim().replace(/\.(odt|ods|odp)$/i,""));
      const {space,node:parent}=folder;
      const source=blank(type);
      const node=await bridge.call("upload",{space,parent,name:base+"."+type,media:source.type,modified:Date.now()},source);
      open({...await bridge.call("entry",{space,node}),space});
    } catch(e){error=message(e);}
    finally {busy=false;}
  }
</script>

<Modal title="New Office file" onClose={close} {busy}>
  <form onsubmit={submit}>
    <div class="kinds">
      {#each types as format}
        {@render choice(format)}
      {/each}
    </div>
    {#snippet choice(format:typeof types[number])}
      {const Icon=$derived(format.icon)}
      <button type="button" class={format.ext} aria-pressed={format.ext===type} onclick={()=>type=format.ext}>
        <Icon size={24}/><span>{format.label}</span><small>{format.ext.toUpperCase()}</small>
      </button>
    {/snippet}
    <label>Name<input data-focus required bind:value={name} placeholder="File name" disabled={busy}/></label>
    <p>Saved as an encrypted OpenDocument file in <bdi>{folder.name}</bdi>.</p>
    {#if runtime?.phase}
      <Progress {runtime}/>
      {#if runtime.downloaded!==undefined}<p>You can start in Quick edit while Office downloads{runtime.mode==="local"?"":" from cdn.zetaoffice.net"}.</p>{/if}
    {/if}
    {#if error}<p role="alert">{error}</p>{/if}
    <div class="modal-actions">
      <Button disabled={busy} onclick={close}>Cancel</Button>
      <Button type="submit" class="primary" disabled={busy}>Create and edit</Button>
    </div>
  </form>
</Modal>

<style>
  .kinds{display:grid;grid-template-columns:repeat(3,minmax(0,1fr));gap:9px;margin:4px 0 22px}
  .kinds button{padding:17px 3px 13px;border:1px solid var(--line);display:grid;justify-items:center;gap:3px;font-size:clamp(11px,3vw,13px);font-weight:580;border-radius:12px}
  .kinds button:hover{background:var(--hover)}
  .kinds button[aria-pressed=true]{border-color:var(--blue);background:#f0f5ff;box-shadow:0 0 0 1px var(--blue)}
  .kinds :global(svg){margin-bottom:6px;color:var(--blue)}
  .kinds .ods :global(svg){color:var(--green)}
  .kinds .odp :global(svg){color:#c8552f}
  small,p{color:var(--muted);font-weight:430;font-size:12px}
  small{font-size:10px;letter-spacing:.06em}
  p[role=alert]{color:var(--red)}
</style>
