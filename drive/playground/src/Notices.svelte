<script lang="ts">
  import { gunzipSync } from "fflate";
  import { FileDown } from "@lucide/svelte";
  import { save } from "./save";
  const data = document.getElementById("notices")?.textContent;
  function download() {
    const packed = Uint8Array.from(atob(data!), c => c.charCodeAt(0));
    const text = new Uint8Array(gunzipSync(packed));
    save("Sync-notices.txt", new Blob([text], { type: "text/plain;charset=utf-8" }));
  }
</script>

{#if data}
  <button class="text-btn" onclick={download}><FileDown size={14}/>License and notices</button>
{/if}

<style>
  button { font-size:12px; color:var(--secondary); align-self:flex-start; padding:4px 11px }
</style>
