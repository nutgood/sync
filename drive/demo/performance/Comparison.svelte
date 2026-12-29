<script lang="ts">
  import { Moon, Sun } from "@lucide/svelte";
  import mark from "../../src/art/mark.svg?inline";
  import { clock, difference, fmt, median, profiles, sig, size } from "./format";
  import Pair from "./Pair.svelte";

  type Timing = {
    values: number[][]; change: number; ok: boolean; compared: boolean;
    reason?: "different" | "unknown"; // Why the 10% check skips this download.
  };
  type Case = {
    ids: number[]; network: string; link: string; storage: string; deployment: string; profile: string;
    files: number; bytes: number; output?: "opfs" | "indexeddb" | "download"; local: number[][]; timings: Timing[];
  };
  let {cases, passed, checked, releases}: {
    cases: Case[]; passed: number; checked: number; releases?: string[][];
  } = $props();
  const skipped = $derived((["different", "unknown"] as const).map(reason => ({
    reason, count: cases.filter(c => c.timings.some(t => t.reason === reason)).length,
  })).filter(group => group.count));
  const labels = $derived(releases ? ["Before", "After"] : ["Drive", "SDK"]);
  const digest = (image: string) => image.split("@sha256:")[1].slice(0, 12);
  const captions = ["Upload to the other device", "Cold download and save"];
  const networkNames: Record<string, string> = {
    ...profiles,
    "fiber-narrow-fiber": "Bandwidth drop", limited: "Slow upload", narrow: "Slow download",
  };
  const network = (name: string) => Object.hasOwn(networkNames, name) ? networkNames[name] : name;
  const storage = (name: string) => name === "sqlite-files" ? "SQLite and files" :
    name === "postgres-nfs" ? "PostgreSQL and NFS" :
    name === "postgres-s3" ? "PostgreSQL and S3" : name;
  const mixedStorage = $derived(cases.some(c => c.storage !== cases[0].storage));
  const mixedProfiles = $derived(cases.some(c => c.deployment !== cases[0].deployment || c.profile !== cases[0].profile));
  const describe = (c: Case) => c.files > 1 ? c.files + " × " + size(c.bytes) :
    c.bytes % 1e6 ? size(c.bytes) : fmt(c.bytes / 1e6) + " MB";
  const elapsed = (ms: number) => clock(ms / 1000);
  let dark = $state(matchMedia("(prefers-color-scheme: dark)").matches);
  // Show a missed target immediately, or the largest transfer when all pass.
  let selected = $derived(cases.find(c => c.timings.some(t => !t.ok)) ??
    cases.reduce((a, b) => a.files * a.bytes >= b.files * b.bytes ? a : b));
  const destination = $derived(selected.output === "opfs" ? "OPFS" :
    selected.output === "download" ? "Browser download" :
    selected.output === "indexeddb" ? "IndexedDB" : "");
</script>

<div class={["app", {dark}]}>
  <header class="mast">
    <div class="shell top">
      <div class="brand"><img alt="" src={mark} width="32" height="32" />Sync <span>Performance</span></div>
      <button class="theme" aria-label={dark ? "Light theme" : "Dark theme"} onclick={() => (dark = !dark)}>
        {#if dark}<Sun size={19} />{:else}<Moon size={19} />{/if}
      </button>
    </div>
  </header>
  <main class="shell">
    <div class="intro">
      <div>
        {#if releases}
          <h1>Drive release comparison</h1>
          {#each releases as pins, i}
            <p>{labels[i]} · Sync {digest(pins[0])} · Drive {digest(pins[1])}</p>
          {/each}
        {:else}
          <h1>SDK transfers</h1>
          <p>
            {passed} of {checked} comparable medians met the 10% slowdown limit.
            {#each skipped as {reason, count}}
              {count} download {count === 1 ? "median was" : "medians were"} not checked because
              {reason === "different" ? "the apps save differently" : "a log does not say where its app saved"}.
            {/each}
          </p>
        {/if}
      </div>
    </div>
    <div aria-live="polite">
      <div class="controls">
        <div class="network">
          <strong>{network(selected.network)} · {describe(selected)}</strong>
          <span>{selected.link}</span>
        </div>
        <span class="hint">
          {storage(selected.storage)} · {selected.deployment === "split" ? "Separate origins" : selected.deployment}
          · {selected.profile === "disk" ? "On disk" : selected.profile + " profile"}
          · {selected.ids.length} paired {selected.ids.length === 1 ? "trial" : "trials"}
        </span>
      </div>
      <div class="two">
        {#each selected.timings as timing, i}
          {const rate = $derived(sig(selected.files * selected.bytes / 1000 / median(timing.values[1])))}
          {const note = $derived(i ? destination : "Local save " + elapsed(median(selected.local[1])))}
          <Pair
            title={captions[i]}
            values={timing.values}
            format={elapsed}
            {labels}
            tone={i ? "teal" : "blue"}
            note={labels[1] + " " + rate + " MB/s" + (note ? " · " + note : "")}
          />
        {/each}
      </div>
    </div>
    <section class="panel series">
      <div class="section-head">
        <h2>{releases ? "Change in median transfer time" : "SDK time compared with Drive"}</h2>
      </div>
      <table class="comparison" aria-label="Change in elapsed time">
        <thead>
          <tr><th scope="col">Transfer</th><th scope="col">Upload</th><th scope="col">Download</th></tr>
        </thead>
        <tbody>
          {#each cases as c}
            <tr class={{selected: selected === c}}>
              <th scope="row">
                <button aria-pressed={selected === c} onclick={() => (selected = c)}>
                  {network(c.network)} · {describe(c)}
                  {#if mixedStorage} · {storage(c.storage)}{/if}
                  {#if mixedProfiles} · {c.deployment} · {c.profile}{/if}
                </button>
              </th>
              {#each c.timings as t}
                <td class={{miss: !t.ok}}>
                  {difference(t.change)}
                  {#if !t.ok}<small>Over limit</small>{:else if !releases && !t.compared}<small>Not checked</small>{/if}
                </td>
              {/each}
            </tr>
          {/each}
        </tbody>
      </table>
      <p class="caption">Negative values mean less time. Select a transfer for both medians and individual trials.</p>
    </section>
    <details>
      <summary>Individual trials for {network(selected.network)} · {describe(selected)}</summary>
      <div class="method">
        <p>
          Upload includes the local save and ends when the receiving device lists the files.
          Download includes saving.
          {#if releases}
            Both releases save selections as ZIP files. The harness compares every saved file with the input.
          {:else if selected.output === "download"}
            Both apps export selections as ZIP files through the browser download manager.
          {:else}
            For selections, Drive saves a ZIP and the SDK saves separate files.
          {/if}
          {#if selected.timings[1].reason === "different"}
            The apps save this download to different kinds of destinations, so the 10% check skips it.
          {:else if selected.timings[1].reason === "unknown"}
            A log does not say where its app saved this download, so the 10% check skips it.
          {/if}
          {#if !releases}
            Drive’s times also include its interface. The SDK’s end in application code.
          {/if}
          {#if !releases}The 10% check uses unrounded times for each direction.{/if}
          All trial times below are in milliseconds.
        </p>
        <table aria-label="Trial times">
          <thead>
            <tr><th scope="col">Trial</th><th scope="col">Local</th><th scope="col">Upload</th><th scope="col">Download</th></tr>
          </thead>
          <tbody>
            {#each selected.ids as id, j}
              {#each labels as name, i}
                <tr>
                  <th scope="row">{name} {id}</th>
                  <td>{fmt(selected.local[i][j])}</td>
                  {#each selected.timings as t}<td>{fmt(t.values[i][j])}</td>{/each}
                </tr>
              {/each}
            {/each}
          </tbody>
        </table>
      </div>
    </details>
    {#if releases}
      <details>
        <summary>Image digests</summary>
        <div class="method">
          {#each releases as pins, i}
            <p><strong>{labels[i]}</strong></p>
            {#each pins as pin}<code>{pin}</code>{/each}
          {/each}
        </div>
      </details>
    {/if}
  </main>
</div>

<style>
  code { display: block; overflow-wrap: anywhere }
  code + p { margin-top: 1em }
  .network strong { color: var(--ink); font-size: 15px }
  .caption { margin: 10px 5px 2px }
  .miss { color: var(--loss); font-weight: 650 }
  td small { display: block; font-size: 11px }
  button { overflow-wrap: anywhere }
</style>
