<script lang="ts">
  import { untrack } from "svelte";
  import { FilePenLine } from "@lucide/svelte";
  import type { ServerDocuments } from "../filesystem/office";
  import { message, type Bridge } from "../bridge";
  import { safeName } from "../model";
  import { ROOT, type Item } from "../types";
  import type { Destination } from "./formats";
  import Button from "../ui/Button.svelte";
  import Modal from "../ui/Modal.svelte";

  let {bridge,readable,server,space,name,bytes,format,close,open}:{
    bridge:Bridge;readable:boolean;server?:ServerDocuments;space:string;name:string;bytes:Blob;format:Destination;
    close:()=>void;open:(file:Item)=>void;
  }=$props();
  let title=$state(untrack(()=>name.replace(/\.[^/.]+$/,"")));
  let error=$state("");
  let busy=$state(false);
  async function submit(event:SubmitEvent){
    event.preventDefault();
    if(busy) return;
    busy=true;
    try {
      const suffix="."+format;
      const base=title.trim();
      const filename=safeName(safeName(base.toLowerCase().endsWith(suffix)?base.slice(0,-4):base)+suffix);
      if(server){open(await server.create(filename,bytes));return;}
      const node=await bridge.call("upload",{space,parent:ROOT,name:filename,media:bytes.type,modified:Date.now()},bytes);
      open({...await bridge.call("entry",{space,node}),space});
    } catch(e){error=message(e);}
    finally {busy=false;}
  }
</script>

<Modal title="Edit a copy" onClose={close} {busy}>
  <form onsubmit={submit}>
    <p>Save an editable {format.toUpperCase()} copy in <bdi>{server?.folder.name??"My drive"}</bdi>. {#if server || readable}This copy will be unencrypted on the server. {/if}The original stays unchanged. Some formatting and embedded features may differ after conversion.</p>
    <label>Copy name
      <span><input bind:value={title} required disabled={busy} aria-label="Copy name"/>.{format}</span>
    </label>
    {#if error}<p class="notice error" role="alert">{error}</p>{/if}
    <div class="modal-actions">
      <Button disabled={busy} onclick={close}>Cancel</Button>
      <Button type="submit" class="primary" icon={FilePenLine} disabled={busy||!title.trim()}>{busy?"Creating…":"Create and edit"}</Button>
    </div>
  </form>
</Modal>

<style>
  label span{display:flex;align-items:center;gap:6px;color:var(--muted)}
</style>
