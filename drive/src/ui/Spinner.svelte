<script lang="ts">
  import { LoaderCircle } from "@lucide/svelte";
  let {size = 19}: {size?: number} = $props();
</script>

<LoaderCircle class="spin" {size} aria-label="Working"/>
