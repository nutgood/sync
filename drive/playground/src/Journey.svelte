<script lang="ts">
  import { Check } from "@lucide/svelte";
  let {stages,step}:{stages:string[];step:number}=$props();
</script>
<ol aria-label="Progress">
  {#each stages as label,index}
    <li aria-current={step===index?"step":undefined} class={ {done:step>index} }>
      <b>{#if step>index}<Check size={12} strokeWidth={2.8}/>{:else}{index+1}{/if}</b>{label}
    </li>
  {/each}
</ol>
<style>
  ol{display:flex;margin:0;padding:0;align-items:center;gap:8px;list-style:none;flex-wrap:wrap}
  li{display:flex;align-items:center;gap:6px;font-size:12px;color:#757d96;white-space:nowrap}
  li:not(:last-child):after{content:"";width:clamp(8px,3cqw,44px);height:1px;background:#d7dceb;margin-left:2px}
  li b{font-variant-numeric:tabular-nums;font-size:11px;display:grid;place-items:center;width:19px;height:19px;border-radius:50%;background:#f0f2f8}
  .done{color:#06755f}
  .done b{background:#daf8ee}
  [aria-current]{color:var(--primary);font-weight:600}
  [aria-current] b{background:var(--primary);color:white}
</style>
