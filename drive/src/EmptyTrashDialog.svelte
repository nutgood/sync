<script lang="ts">
  import { onMount } from "svelte";
  import { Trash2, UsersRound } from "@lucide/svelte";
  import Modal from "./ui/Modal.svelte";
  import Button from "./ui/Button.svelte";
  import Spinner from "./ui/Spinner.svelte";
  import { message } from "./bridge";
  import type { Id, Item } from "./types";
  import type { SheetProps } from "./content";

  let { bridge, close, changed, success, files, all, other }: SheetProps & {
    files:Item[]; all:boolean; other:boolean;
  } = $props();
  type Plan = {space:Id; nodes:Id[]; confirmation:string};
  let plans = $state.raw<Plan[]>([]);
  let items = $state(0);
  let shortcuts = $state(0);
  let busy = $state(false);
  let waiting = $state(false);
  let error = $state("");
  const controller = new AbortController();
  const action = $derived(all ? "Empty trash" : files[0].mount ? "Remove from trash" : "Delete forever");

  async function preview(){
    waiting=false;
    items=0;
    shortcuts=0;
    plans=[];
    error="";
    const groups = new Map<Id,Id[]>();
    for (const file of files) {
      if (!groups.has(file.space)) groups.set(file.space,[]);
      groups.get(file.space)!.push(file.id);
    }
    const ready:Plan[] = [];
    // A move appears locally before its signed batch has been acknowledged.
    // Bound the wait across the whole dialog. Only retry the initial preview.
    const delays=[100,200,400,800,1000,1500,2000];
    try {
      for (const [space,nodes] of groups) {
        if (controller.signal.aborted) return;
        let plan = await bridge.trashPlan({space,nodes},controller.signal);
        while ("waiting" in plan) {
          if (controller.signal.aborted) return;
          const delay=delays.shift();
          if (delay===undefined) throw new Error("Recent changes haven’t finished syncing. Check Sync details before emptying Trash.");
          waiting=true;
          await new Promise<void>(resolve=>{
            const timer=setTimeout(resolve,delay);
            controller.signal.onabort=()=>{clearTimeout(timer);resolve();};
          });
          controller.signal.onabort=null;
          if (controller.signal.aborted) return;
          plan=await bridge.trashPlan({space,nodes},controller.signal);
        }
        waiting=false;
        if (controller.signal.aborted) return;
        items += plan.items;
        shortcuts += plan.shortcuts;
        ready.push({space,nodes,confirmation:plan.confirmation});
      }
      plans = ready;
    } catch (e) {
      if (!controller.signal.aborted) { error = message(e); changed(); }
    }
  }
  onMount(()=>{ void preview(); return ()=>controller.abort(); });

  async function confirm(){
    if (busy || error || !plans.length) return;
    busy = true;
    try {
      for (const plan of plans) await bridge.call("discardTrash",plan);
      close();
      success(all && !other ? "Trash emptied" : items ? "Permanently deleted" : "Removed from trash");
    } catch (e) {
      error=message(e);
    } finally { busy=false; changed(); }
  }
</script>

<Modal title={action+"?"} onClose={close} {busy}>
  {#if error}
    <div role="alert" class="notice error">{error}</div>
    <p>Sync again and review what’s left in Trash. Completed deletions can’t be undone.</p>
  {:else if !plans.length}
    <div class="summary" role="status"><Spinner/> {waiting?"Waiting for recent changes to sync…":"Checking items and folder contents…"}</div>
  {:else}
    {#if !all}<strong class="name"><bdi>{files[0].name}</bdi></strong>{/if}
    {#if items}
      <div class="summary">
        <Trash2 size={21}/>
        <div><strong>{items.toLocaleString()} {items === 1 ? "item" : "items"} will be deleted forever</strong>
          <p>Includes folder contents and file versions. You won’t be able to restore them on any device.</p></div>
      </div>
    {/if}
    {#if shortcuts}
      <div class="summary">
        <UsersRound size={21}/>
        <div><strong>{shortcuts.toLocaleString()} shared {shortcuts===1?"shortcut":"shortcuts"}</strong>
          <p>Removed from Trash only. Shared files and links stay active. Manage access in Shared.</p></div>
      </div>
    {/if}
    {#if other}<p>Items in other people’s drives will stay in Trash.</p>{/if}
    {#if items}<p class="retention">Storage updates after cleanup. Backups, previews saved by older versions of Drive and other copies may still exist.</p>{/if}
  {/if}
  <div class="modal-actions">
    <Button disabled={busy} onclick={close}>{error?"Close dialog":"Cancel"}</Button>
    {#if error && !plans.length}<Button onclick={preview}>Check again</Button>{/if}
    {#if !error}
      <Button class={items ? "danger" : "primary"} disabled={busy || !plans.length} onclick={confirm}>
        {busy?"Removing…":action}
      </Button>
    {/if}
  </div>
</Modal>

<style>
  .name{overflow-wrap:anywhere}
  .summary{display:flex;align-items:flex-start;gap:14px;padding:16px;background:var(--hover);border:1px solid var(--line);border-radius:12px}
  .summary :global(svg){flex:none;color:var(--muted)}
  .summary p{margin:5px 0 0}
  .retention{font-size:13px;color:var(--muted)}
</style>
