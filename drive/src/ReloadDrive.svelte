<script lang="ts">
  import { RefreshCw } from "@lucide/svelte";
  import Button from "./ui/Button.svelte";

  let {path}: {path:string} = $props();
  function reload() {
    // The fresh app reads the original fragment, then clears it on startup.
    history.replaceState(null,"",path);
    location.reload();
  }
</script>

<div class="symbol"><RefreshCw/></div>
<h1>Drive couldn’t start</h1>
<p>This tab may have been open during an update. Check your connection, then reload Drive.</p>
<Button class="primary wide" icon={RefreshCw} onclick={reload}>Reload Drive</Button>
