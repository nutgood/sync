<script lang="ts">
  import Button from "./ui/Button.svelte";
  import { unsaved } from "./release";

  let {tabs}: {tabs:number} = $props();
  let blocked = $state(false);
  function reload() {
    blocked = unsaved();
    if (!blocked) location.reload();
  }
</script>

<div class="notice banner update" role="alert">
  <span>
    {#if blocked}Some work isn’t saved or synced yet. Let it finish, then try again.
    {:else}Drive was updated. Save your work{tabs > 1 ? ", close the other Drive tabs" : ""}, then reload.{/if}
  </span>
  <div class="button-group">
    {#if blocked}<Button class="small" onclick={() => location.reload()}>Reload anyway</Button>{/if}
    <Button class="small" onclick={reload}>Reload Drive</Button>
  </div>
</div>

<style>
  .update { margin:0 0 22px }
  .button-group { flex:none }
  @media(max-width:430px){ .update { flex-wrap:wrap } }
</style>
