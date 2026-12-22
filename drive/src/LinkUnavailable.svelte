<script lang="ts">
  import { Link2Off, RefreshCw } from "@lucide/svelte";
  import AuthFrame from "./ui/AuthFrame.svelte";
  import Button from "./ui/Button.svelte";

  let {problem,retry,busy=false,offline=false}: {
    problem:string; retry?:()=>void; busy?:boolean; offline?:boolean;
  } = $props();
</script>

<AuthFrame>
  <div class="symbol"><Link2Off/></div>
  <h1>Link unavailable</h1>
  <p role="alert">{problem}</p>
  {#if offline}<p class="notice" role="status">Reconnect to the drive before trying again.</p>{/if}
  {#if retry}
    <Button class="primary wide" icon={RefreshCw} onclick={retry} disabled={busy}>Try again</Button>
  {/if}
  <button type="button" class="text-button" onclick={() => location.assign("/")}>Go to sign in</button>
</AuthFrame>
