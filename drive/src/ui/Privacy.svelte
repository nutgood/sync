<script lang="ts">
  import { LockKeyhole, Server } from "@lucide/svelte";
  import type { Confidentiality } from "../types";
  let {profile}: {profile:Confidentiality | null | undefined} = $props();
</script>

{#if profile==="plaintext"}
  <span class="privacy readable" title="The host can read file names, contents and history."><Server size={14}/>Server-readable</span>
{:else if profile==="e2ee"}
  <span class="privacy"><LockKeyhole size={14}/>End-to-end encrypted</span>
{/if}

<style>
  .readable { color: #86520c }
</style>
