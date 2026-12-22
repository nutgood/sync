<script lang="ts">
  import { Bot } from "@lucide/svelte";
  import { initials, type User } from "./api";
  let {user}: {user:User}=$props();
</script>

<span aria-hidden="true" class={["op-avatar","tone-"+(parseInt(user.id.slice(0,2),16)%5)]}>
  {#if user.kind==="machine"}<Bot size={18}/>{:else}{initials(user.name)}{/if}
</span>
