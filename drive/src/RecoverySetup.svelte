<script lang="ts">
  import { ArrowRight, Download } from "@lucide/svelte";
  import { numberedGroups, recoveryFile } from "./recovery";
  import { saveBlob } from "./common";
  import Button from "./ui/Button.svelte";
  import CopyButton from "./ui/CopyButton.svelte";
  import Spinner from "./ui/Spinner.svelte";
  import type { Phase } from "./types";

  let {backup,check=$bindable(false),error=$bindable(""),busy,submit,submitLabel="Open my drive",
    protection="Signing in"}: {
    backup: Extract<Phase,{phase:"backup"}>;
    check:boolean;
    error:string;
    busy:boolean;
    submit:(answers:[number,string][])=>void;
    submitLabel?:string;
    protection?:string;
  } = $props();
</script>

{#if check}
  <p>Enter the two groups from your saved key. Group 1 is FSMK1.</p>
  <form onsubmit={e => {
    e.preventDefault();
    const data = new FormData(e.currentTarget);
    void submit(backup.groups.map(i => [i,String(data.get("group" + (i + 1)))]));
  }}>
    <div class="answer-row">
      {#each [...backup.groups].sort((a,b)=>a-b) as i (i)}
        <label>Group {i + 1}<input type="text" name={"group" + (i + 1)} autocomplete="off" spellcheck="false" required minlength={4}
          maxlength={4} autocapitalize="characters" placeholder="XXXX"/></label>
      {/each}
    </div>
    {#if error}<div role="alert" class="notice error">{error}</div>{/if}
    <Button type="submit" class="primary wide" disabled={busy}>
      {#if busy}<Spinner/>{:else}{submitLabel} <ArrowRight size={17}/>{/if}
    </Button>
    <button type="button" class="text-button" onclick={() => check = false} disabled={busy}>Show key again</button>
  </form>
{:else}
  <p>Keep this key somewhere private, outside Drive. You’ll need it if you lose access to every signed-in device. {protection} alone can’t open your encrypted spaces.</p>
  <div class="recovery" role="group" aria-label="Recovery key">
    <div class="key-grid">
      {#each numberedGroups(backup.text) as group (group.number)}
        <span><small>Group {group.number}</small><code data-private>{group.value}</code></span>
      {/each}
    </div>
  </div>
  <div class="button-group">
    <Button icon={Download} onclick={() => saveBlob(new Blob([recoveryFile(backup.text)],{type:"text/plain;charset=utf-8"}),"Drive recovery key.txt")}>Save key</Button>
    <CopyButton text={backup.text} label="Copy key"/>
  </div>
  {#if error}<div role="alert" class="notice error">{error}</div>{/if}
  <Button class="primary wide" onclick={() => { check = true; error = ""; }}>I saved my key <ArrowRight size={17}/></Button>
{/if}
