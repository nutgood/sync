<script lang="ts">
  import Button from "./ui/Button.svelte";
  import { reload, reloadAnyway, unsaved } from "./release";

  let {tabs,link}: {tabs:number; link:string|null} = $props();
  let blocked = $state(false);
  function request() {
    blocked = unsaved();
    if (!blocked) reload(link);
  }
</script>

<div class="notice banner update" role="alert">
  <span>
    {#if blocked}Some work isn’t saved or synced yet. Let it finish, then try again.
    {:else}Drive was updated. Save your work{tabs > 1 ? ", close the other Drive tabs" : ""}, then reload.{/if}
  </span>
  <div class="button-group">
    {#if blocked}<Button class="small" onclick={() => reloadAnyway(link)}>Reload anyway</Button>{/if}
    <Button class="small" onclick={request}>Reload Drive</Button>
  </div>
</div>

<style>
  .update { margin:0 0 22px }
  .button-group { flex:none }
  @media(max-width:430px){ .update { flex-wrap:wrap } }
</style>
