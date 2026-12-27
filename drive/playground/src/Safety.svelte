<script lang="ts">
  import {CircleCheck, CircleAlert} from "@lucide/svelte";
  let {first,second,labels}:{first:string;second:string;labels:[string,string]}=$props();

  let a=$derived(first.split(" "));
  let b=$derived(second.split(" "));
  let position=$state(0);
  let match=$derived(first===second&&a.length===12);
</script>

<div class="safety">
  <div class="numbers">
    {#each [a,b] as groups,i}
      <div role="group" aria-label={labels[i]}>
        <div class="label">{labels[i]}</div>
        <div class="digits">
          {#each groups as digits,j}
            <button aria-label={"Group "+(j+1)+", "+digits} aria-pressed={position===j}
              class={{different:a[j]!==b[j]}} onclick={()=>position=j}>{digits}</button>
          {/each}
        </div>
      </div>
    {/each}
  </div>
  <div class={["matches",{warn:!match}]}>
    {#if match}
      <CircleCheck size={15}/>All 12 groups match.
    {:else}
      <CircleAlert size={15}/>The numbers differ. Stop here and check the accounts.
    {/if}
  </div>
  <div class="hint">Select a group to find it in both numbers. You chose group {position+1}.</div>
</div>

<style>
  .safety{font-size:12px;container-type:inline-size;min-width:0;line-height:1.4}
  .numbers{display:grid;gap:12px}
  .label{font-weight:570;margin-block-end:5px}
  .digits{display:grid;grid-template-columns:repeat(6,minmax(0,1fr));gap:4px}
  button{font:13px var(--mono);font-variant-numeric:tabular-nums;background:#f4f5fa;color:#393f5d;border:1px solid transparent;border-radius:5px;padding:5px 1px;text-align:center;min-width:0}
  button:hover{border-color:#a392f5}
  button[aria-pressed=true]{color:#5037b7;background:#f0edff;border-color:#9d86ff}
  button.different{background:#ffeedc;color:#863717;border-color:#dc8227}
  .matches{display:flex;align-items:center;gap:6px;color:#117656;font-weight:590;margin:11px 0 4px}
  .warn{color:#af3a1b}
  @container(max-width:332px){.digits{grid-template-columns:repeat(3,minmax(0,1fr))}}
</style>
