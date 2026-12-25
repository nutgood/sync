<script lang="ts">
  import { untrack } from "svelte";
  import { FileSpreadsheet, FileText, Presentation } from "@lucide/svelte";
  import type { ServerDocuments } from "../filesystem/office";
  import { message, type Bridge } from "../bridge";
  import { safeName } from "../model";
  import type { Folder, Item } from "../types";
  import Button from "../ui/Button.svelte";
  import Modal from "../ui/Modal.svelte";
  import { blank, writerCopy, type NewFormat, type WriterSource } from "./new";
  import Progress from "./Progress.svelte";
  import type { Runtime } from "./runtime.svelte";

  let {bridge,readable,server,folder,close,open,runtime,source,initialName}:{
    bridge:Bridge;readable:boolean;server?:ServerDocuments;folder:Folder;runtime?:Runtime;source?:WriterSource;initialName:string;close:()=>void;open:(file:Item)=>void;
  }=$props();
  const types=[
    {ext:"odt",label:"Document",icon:FileText},
    {ext:"ods",label:"Spreadsheet",icon:FileSpreadsheet},
    {ext:"odp",label:"Presentation",icon:Presentation},
  ] as const;
  let type=$state<NewFormat>("odt");
  let name=$state(untrack(()=>initialName));
  let error=$state("");
  let busy=$state(false);

  async function submit(e:SubmitEvent){
    e.preventDefault();
    if(busy) return;
    busy=true;
    try {
      const extension=source ? /\.odt$/i : /\.(odt|ods|odp)$/i;
      const base=safeName(name.trim().replace(extension,""));
      const filename=safeName(base+"."+type);
      const {space,node:parent}=folder;
      const bytes=source?writerCopy(source.state):blank(type);
      if(server){open(await server.create(filename,bytes));return;}
      const node=await bridge.call("upload",{space,parent,name:filename,media:bytes.type,modified:Date.now()},bytes);
      open({...await bridge.call("entry",{space,node}),space});
    } catch(e){error=message(e);}
    finally {busy=false;}
  }
</script>

<Modal title={source?"Make a Writer copy":"New Office file"} onClose={close} {busy}>
  <form onsubmit={submit}>
    {#if source}
      <p class="copy">Open a separate .odt file in <strong>My drive</strong>. The original keeps its collaborators and version history. Changes to one won’t update the other.</p>
    {:else}
      <div class="kinds">
        {#each types as format}
          {@render choice(format)}
        {/each}
      </div>
    {/if}
    {#snippet choice(format:typeof types[number])}
      {const Icon=$derived(format.icon)}
      <button type="button" class={format.ext} aria-pressed={format.ext===type} onclick={()=>type=format.ext}>
        <Icon size={24}/><span>{format.label}</span><small>{format.ext.toUpperCase()}</small>
      </button>
    {/snippet}
    <label>Name<input data-focus required bind:value={name} placeholder="File name" disabled={busy}/></label>
    {#if source}
      <p>Text and formatting are copied. Fields and list items appear as text at the end.</p>
    {/if}
    {#if server || readable}
      <p>Anyone with access to the server storage can read this new OpenDocument file in <bdi>{folder.name}</bdi>.</p>
    {:else}
      <p>Saved as an encrypted OpenDocument file in <bdi>{folder.name}</bdi>.</p>
    {/if}
    {#if runtime?.phase}
      <Progress {runtime}/>
      {#if runtime.downloaded!==undefined}<p>You can start in Quick edit while Office downloads{runtime.mode==="local"?"":" from cdn.zetaoffice.net"}.</p>{/if}
    {/if}
    {#if error}<p role="alert">{error}</p>{/if}
    <div class="modal-actions">
      <Button disabled={busy} onclick={close}>Cancel</Button>
      <Button type="submit" class="primary" disabled={busy}>{source?"Create copy and edit":"Create and edit"}</Button>
    </div>
  </form>
</Modal>

<style>
  .copy{font-size:14px;line-height:1.5;color:inherit;margin:0 0 16px}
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
