<script lang="ts">
  import type { StorageStatus } from "./types";
  let {status}:{status:StorageStatus} = $props();
  const issues=$derived(status.issues ?? []);
  const more=$derived((status.issue_count ?? 0)-issues.length);
</script>

{#if issues.length}
  <section aria-label="Items that need attention">
    <strong>Items that need attention</strong>
    <p>These items stay unchanged in both places. Everything else keeps syncing.</p>
    <ul>
      {#each issues as issue (issue.path)}
        <li><bdi>{issue.path}</bdi><small>{issue.reason}</small></li>
      {/each}
    </ul>
    {#if more>0}<p>{more.toLocaleString()} more not shown.</p>{/if}
  </section>
{/if}

<style>
  section { display:grid; gap:8px; font-size:13px; line-height:1.5; overflow-wrap:anywhere }
  p { margin:0; color:var(--muted) }
  ul { list-style:none; margin:0; padding:0; display:grid; gap:10px; max-height:240px; overflow:auto }
  li { display:grid; gap:2px }
  bdi { font-weight:600 }
  small { color:var(--muted); font-size:12px }
</style>
