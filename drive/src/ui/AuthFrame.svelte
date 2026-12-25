<script lang="ts">
  import type { Snippet } from "svelte";
  import Brand from "./Brand.svelte";
  import { ShieldCheck } from "@lucide/svelte";
  import art from "../art/flight.webp";
  let {children}: {children: Snippet} = $props();
</script>

<main class="auth">
  <section class="auth-left">
    <Brand/>
    <div class="auth-content">{@render children()}</div>
    <div class="auth-foot"><span class="privacy"><ShieldCheck size={14}/>Private access</span><span>{location.host}</span></div>
  </section>
  <div class="auth-art"><img src={art} alt="A paper plane soaring above an alpine lake"/></div>
</main>
