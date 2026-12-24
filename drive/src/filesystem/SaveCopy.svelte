<script lang="ts">
  import { untrack } from "svelte";
  import Modal from "../ui/Modal.svelte";
  import Button from "../ui/Button.svelte";
  import { reason,validate } from "./client";
  let {conflict}:{conflict:{name:string;save:(value?:string)=>void}}=$props();
  let name=$state(untrack(()=>conflict.name));
  let error=$state("");
  function save(e:SubmitEvent){
    e.preventDefault();
    try{conflict.save(validate(name));}catch(e){error=reason(e);}
  }
</script>
<Modal title="Keep both files?" onClose={()=>conflict.save()}>
  <p>The original changed or this name is already taken. Save your changes as a separate file in the same folder.</p>
  <form onsubmit={save}>
    <label>New file name<input data-focus required bind:value={name}/></label>
    {#if error}<p class="notice error" role="alert">{error}</p>{/if}
    <div class="modal-actions">
      <Button onclick={()=>conflict.save()}>Cancel</Button>
      <Button class="primary" type="submit">Save a copy</Button>
    </div>
  </form>
</Modal>
<style>form{display:grid;gap:16px}</style>
