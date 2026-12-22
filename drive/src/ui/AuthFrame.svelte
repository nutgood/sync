<script lang="ts">
  import type { Snippet } from "svelte";
  import Brand from "./Brand.svelte";
  import Privacy from "./Privacy.svelte";
  import art from "../art/flight.webp";
  let {children}: {children: Snippet} = $props();
</script>

<main class="auth">
  <section class="auth-left">
    <Brand/>
    <div class="auth-content">{@render children()}</div>
    <div class="auth-foot"><Privacy/><span>{location.host}</span></div>
  </section>
  <div class="auth-art"><img src={art} alt="A paper plane soaring above an alpine lake"/></div>
</main>
