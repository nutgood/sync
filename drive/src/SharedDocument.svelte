<script lang="ts">
  import { onMount } from "svelte";
  import { message, type Bridge } from "./bridge";
  import { target } from "./model";
  import type { DocumentState, Item } from "./types";
  import DocumentData from "./DocumentData.svelte";
  import DocumentSurface from "./DocumentSurface.svelte";
  import Spinner from "./ui/Spinner.svelte";

  let { bridge, file }: { bridge: Bridge; file: Item } = $props();
  let value = $state.raw<DocumentState>();
  let error = $state("");

  onMount(() => {
    let stopped = false;
    let loading = false;
    async function read() {
      if (stopped || loading) return;
      loading = true;
      try {
        const next = await bridge.call("document",target(file));
        if (!stopped) { value = next; error = ""; }
      } catch (e) {
        if (!stopped) { value = undefined; error = message(e); }
      } finally { loading = false; }
    }
    void read();
    const off = bridge.on(e => { if (e.type === "changed") void read(); });
    const poll = setInterval(() => { if (!document.hidden) void read(); }, 5000);
    return () => { stopped = true; off(); clearInterval(poll); };
  });
</script>

<section aria-label="Shared document">
  {#if error}<div role="alert" class="notice error">{error}</div>
  {:else if value}
    <DocumentSurface runs={value.runs}/>
    {#if value.items.length || Object.keys(value.fields).length}
      <div class="extra"><DocumentData {value}/></div>
    {/if}
  {:else}<div class="inline"><Spinner/>Opening document…</div>{/if}
</section>

<style>
  section {
    margin:22px auto; border:1px solid var(--line); background:white; border-radius:16px;
    overflow:hidden; max-width:920px; --paper-height:min(58dvh,520px); box-shadow:0 3px 16px #12397106;
  }
  .extra { padding:clamp(22px,4vw,48px); border-top:1px solid var(--line) }
  .inline { padding:24px }
</style>
