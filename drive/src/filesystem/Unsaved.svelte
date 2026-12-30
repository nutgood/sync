<script lang="ts">
  import { warnBeforeLeaving } from "../release";
  import Button from "../ui/Button.svelte";
  import Modal from "../ui/Modal.svelte";
  import type { Hold } from "../drive-state.svelte";

  // Mount this only while there is text to lose. It holds Back, closing the
  // tab and the caller's own close button until the owner decides.
  let {hold,close,busy}:{hold:Hold;close:()=>void;busy:boolean}=$props();
  let asking=$state(false);
  let leave:(()=>void)|undefined;
  export function ask(next?:()=>void){
    // A save in progress closes the editor itself, or reports its failure.
    if(busy)return;
    leave=next;
    asking=true;
  }
  $effect(()=>hold(ask));
  function discard(){
    const next=leave;
    close();
    next?.();
  }
</script>

<svelte:window onbeforeunload={warnBeforeLeaving}/>
{#if asking}
  <Modal title="Discard your changes?" onClose={()=>asking=false}>
    <p>These edits haven’t been saved to the server.</p>
    <div class="modal-actions">
      <Button onclick={()=>asking=false}>Keep editing</Button>
      <Button class="danger" onclick={discard}>Discard changes</Button>
    </div>
  </Modal>
{/if}
