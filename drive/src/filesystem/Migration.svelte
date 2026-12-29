<script lang="ts">
  import { CircleAlert, CircleCheck, RefreshCw } from "@lucide/svelte";
  import { readable } from "../common";
  import IconButton from "../ui/IconButton.svelte";
  import Spinner from "../ui/Spinner.svelte";
  import { reason, retry, type LibraryClient } from "./client";
  import type { MigrationReview } from "./types";

  let {client}:{client:LibraryClient}=$props();
  let review=$state.raw<MigrationReview>();
  let blocked=$state(true);
  let running=$state(false);
  let error=$state("");
  let refresh=$state(0);
  $effect(()=>{
    void refresh;
    let active=true;
    error="";
    review=undefined;
    running=false;
    void (async()=>{
      try{
        // A large library takes longer than one request. The server keeps
        // checking between them and replies with the counts so far.
        do{
          const result=await retry(()=>client.request({op:"reviewMigration"},"migration"));
          if(!active)return;
          ({blocked,review,running=false}=result);
        }while(running);
      }catch(e){if(active)error=reason(e);}
    })();
    return ()=>{active=false;};
  });
</script>

<section aria-label="Migration check">
  {#if error}
    <div role="alert">{error} Keep the current library connected until the check completes.</div>
  {:else if !review || running}
    <div role="status"><Spinner size={16}/>Checking the library and its history…</div>
    {#if review}
      <p>{review.files.toLocaleString()} files · {review.folders.toLocaleString()} folders checked so far. Large libraries can take a while.</p>
    {/if}
  {:else}
    <div class={["heading",{blocked}]} role="status">
      {#if blocked}<CircleAlert size={18}/>Keep this library connected
      {:else}<CircleCheck size={18}/>No migration blockers found{/if}
    </div>
    <p>{review.files.toLocaleString()} files · {review.folders.toLocaleString()} folders · {readable(review.bytes)}</p>
    {#if blocked}
      <p>Resolve these issues before importing the current files into a Sync space.</p>
      <ul>
        {#if review.readers || review.editors}
          <li>Access grants · {review.readers} read-only, {review.editors} write</li>
        {/if}
        {#if review.versions}<li>Earlier versions · {review.versions.toLocaleString()}</li>{/if}
        {#if review.trash}<li>Items in Trash · {review.trash.toLocaleString()}</li>{/if}
        {#if review.uploads}<li>Unfinished uploads · {review.uploads.toLocaleString()}</li>{/if}
        {#if review.pending}<li>Version copies, recovery or cleanup in progress · {review.pending.toLocaleString()}</li>{/if}
        {#if review.ignored}<li>Ignored files or folders · {review.ignored.toLocaleString()}</li>{/if}
        {#if review.unsupported}<li>Unsupported files or folders · {review.unsupported.toLocaleString()}</li>{/if}
        {#if review.changed}<li>Files that differ from the index. Let the server rescan them.</li>{/if}
      </ul>
      {#if review.ignored}<p>Files hidden by library rules could become visible in the new space.</p>{/if}
      <p>Finish pending work and have the operator preserve any grants, history and Trash. Check again before switching.</p>
    {:else}
      <p>Ask the operator to pause writes and back up the files, private state and index together. Recheck before disconnecting this library and reviewing the import in an empty server-readable space.</p>
    {/if}
  {/if}
  <footer>
    This check leaves the library unchanged.
    {#if (review && !running) || error}
      <IconButton label="Check migration again" onclick={()=>refresh++}><RefreshCw size={15}/></IconButton>
    {/if}
  </footer>
</section>

<style>
  section { display:grid; gap:13px; color:var(--muted); line-height:1.5; font-size:14px }
  div,footer { display:flex; gap:8px; align-items:center }
  .heading { font-weight:650; font-size:16px; color:#19735a }
  .blocked { color:#94530f }
  p { margin:0 }
  ul { margin:0; padding:12px 16px 12px 34px; border-radius:12px; color:var(--ink); background:var(--hover); list-style:disc }
  li+li { margin-top:6px }
  footer { justify-content:space-between; font-size:13px }
  [role="alert"] { color:#a12f2f }
</style>
