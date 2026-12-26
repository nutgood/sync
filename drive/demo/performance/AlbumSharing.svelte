<script lang="ts">
  import { ArrowLeft, ArrowRight, Check, RotateCcw } from "@lucide/svelte";
  import { rows } from "./data";

  // These observations come from the example's verified SQLite queries.
  // The playback is entirely local. It never changes a real library.
  const data = rows("reference-example", 24);
  const people = ["Alice", "Bob", "Charlie"];
  const stages = [
    ["Link two albums", "One photo, two captions",
      "Alice belongs to both albums. She sees one title and two different captions. Bob sees Family and Charlie sees Vacation."],
    ["Edit offline", "An offline edit survives a restart",
      "The owner changes the title while offline, closes SQLite and reopens it. All three readers get the same new title after sync."],
    ["Edit a caption", "Only Family changes",
      "The owner edits the Family caption. Alice and Bob see the change. Charlie’s copy of the Vacation caption stays the same."],
    ["Remove one link", "Bob loses the photo",
      "Family still exists, but it no longer contains this photo. Alice can still open the original through Vacation."],
    ["Publish a revision", "The next title reaches two people",
      "The owner publishes Thaw. Alice and Charlie get the new revision through Vacation. Bob’s old access no longer works."],
    ["Remove a member", "Alice loses her last path",
      "Alice leaves Vacation. She still has Family, which no longer links to this photo. Only Charlie can open it now."],
    ["Trash the source", "Charlie reconnects",
      "The owner deletes the photo while Charlie is offline. Access ends on the server immediately. Charlie’s view updates when he reconnects."],
    ["Restore privately", "The photo returns for the owner",
      "The owner recovers Thaw with a new identity. Sync rejects an old request to link the previous photo. Nobody else regains access."],
  ].map(([label, title, body], index) => {
    const readers = data.filter(r => +r.step === index + 1);
    if (readers.length !== people.length || readers.some((r, i) => r.reader !== people[i]))
      throw new Error("Incomplete reader views at step " + (index + 1));
    return { label, title, body, readers };
  });

  let selected = $state(0);
  const stage = $derived(stages[selected]);
  const visible = $derived(stage.readers.filter(r => r.title).length);
  const last = $derived(selected === stages.length - 1);
  function caption(has: string, value: string) {
    return has === "1" ? value || "Empty album" : "No access";
  }
</script>

<div class="replay">
  <section class="steps panel" aria-label="Recorded changes">
    <h2>Follow one photo</h2>
    <div class="step-list">
      {#each stages as step, i}
        <button aria-pressed={selected === i} onclick={() => (selected = i)}>
          <span>{i + 1}</span>{step.label}
        </button>
      {/each}
    </div>
  </section>
  <section class="views panel" aria-label="Reader views">
    <div class="pager">
      <strong>Step {selected + 1} of {stages.length}</strong>
      <button aria-label="Previous change" disabled={!selected} onclick={() => selected--}><ArrowLeft size={16}/></button>
      <button class="next" onclick={() => (selected = (selected + 1) % stages.length)}>
        {#if last}Replay <RotateCcw size={15}/>{:else}Next change <ArrowRight size={16}/>{/if}
      </button>
    </div>
    <div aria-live="polite" aria-atomic="true">
      <div class="text">
        <h2>{stage.title}</h2>
        <p>{stage.body}</p>
      </div>
      <table aria-label="Contents of each reader’s SQLite database">
        <thead><tr><th>Reader</th><th>Photo</th><th>Family</th><th>Vacation</th></tr></thead>
        <tbody>
          {#each stage.readers as r}
            <tr>
              <th scope="row">{r.reader}</th>
              <td class={{shown: r.title}}>{r.title || "No access"}</td>
              <td class={{linked: r.familyCaption}}>{caption(r.family, r.familyCaption)}</td>
              <td class={{linked: r.vacationCaption}}>{caption(r.vacation, r.vacationCaption)}</td>
            </tr>
          {/each}
        </tbody>
      </table>
      <p class="total"><Check size={17}/>{visible} of 3 readers can open the photo</p>
    </div>
  </section>
</div>
<section class="summary panel">
  <h2>What each reader could see</h2>
  <table>
    <thead><tr><th>Change</th>{#each people as person}<th>{person}</th>{/each}</tr></thead>
    <tbody>
      {#each stages as item, i}
        <tr>
          <th scope="row">{i + 1}. {item.label}</th>
          {#each item.readers as r}
            <td><strong>{r.title || "No photo"}</strong><br/>
              Family · {caption(r.family, r.familyCaption)}<br/>
              Vacation · {caption(r.vacation, r.vacationCaption)}</td>
          {/each}
        </tr>
      {/each}
    </tbody>
  </table>
</section>
<p class="caption">Recorded from three independent SQLite databases. Each album column shows its caption, an empty album or no access to that album.</p>
<details>
  <summary>How to reproduce these views</summary>
  <p>The Rust example starts a disposable server with the shared references extension enabled. The owner approves disclosure of the relationships. The operator can see the overlap between albums. The titles, captions and private note stay encrypted.</p>
  <p>Run <code>cargo run --locked -p fsync-e2e --example albums -- --csv views.csv</code> from the repository root. Choose a new file for the export. The CSV contains only the example data. Losing access cannot recall an earlier download.</p>
</details>

<style>
  .replay { display: grid; grid-template-columns: minmax(224px, 27%) minmax(0, 1fr); gap: 18px }
  .summary { display: none }
  .step-list { display: grid; gap: 4px; margin: 16px -8px 0 }
  .step-list button { padding: 8px; gap: 11px; text-align: left; justify-content: flex-start; border-radius: 9px; font-size: 14px; font-weight: 540; color: var(--secondary) }
  .step-list button:hover, .step-list button[aria-pressed=true] { background: var(--tint); color: var(--link) }
  .step-list span { display: grid; place-items: center; background: var(--base); font-size: 12px; width: 25px; height: 25px; border-radius: 50%; flex: none }
  .step-list button[aria-pressed=true] span, button.next { background: var(--blue); color: white }
  :global(.dark) button.next, :global(.dark) .step-list button[aria-pressed=true] span { color: var(--bg) }
  .pager, .total { display: flex; align-items: center; gap: 8px }
  .pager strong { margin-right: auto; font-size: 13px; font-weight: 550; color: var(--dim) }
  .pager button { border-radius: 9px; height: 36px; font-weight: 550; gap: 8px; font-size: 13px }
  .pager button:disabled { opacity: .4; cursor: default }
  .pager button:not(.next) { width: 36px; background: var(--base) }
  button.next { padding-inline: 13px }
  .text { margin-top: 22px; min-height: 115px }
  .text h2 { font-size: 23px; line-height: 1.25; letter-spacing: -.6px }
  .text p { margin-top: 7px; color: var(--secondary); max-width: 66ch }
  table { width: 100%; border-collapse: collapse; table-layout: fixed; text-align: left }
  th, td { padding: 14px 5px; border-bottom: 1px solid var(--faint); text-align: inherit; overflow-wrap: anywhere }
  td { color: var(--dim) }
  th { font-weight: 560 }
  thead th { font-size: 13px; color: var(--dim); padding-top: 8px }
  th:first-child { width: 20%; padding-left: 0 }
  td:last-child, th:last-child { padding-right: 0 }
  .shown { color: var(--good); font-weight: 600 }
  .linked { color: var(--ink) }
  .total { width: fit-content; font-size: 13px; padding: 8px 12px; border-radius: 9px; background: var(--tint); color: var(--link); font-weight: 550; margin-top: 18px }
  details p + p { margin-top: 6px }
  code { overflow-wrap: anywhere }
  @media (max-width: 820px) {
    .replay { display: flex; flex-direction: column-reverse }
    .step-list { grid-template-columns: 1fr 1fr }
    .text { min-height: unset; margin-bottom: 12px }
  }
  @media (max-width: 490px) {
    .step-list { margin: 10px -6px 0 }
    .step-list button { font-size: 12px; padding: 5px; gap: 5px }
    th:first-child { width: 22% }
    th, td, thead th { font-size: 12px; padding: 10px 2px }
    .text h2 { font-size: 20px }
    .pager button { font-size: 12px; gap: 4px; padding-inline: 7px }
  }
  @media print {
    .replay { display: none }
    .summary { display: block }
    th, td { font-size: 12px; padding-block: 6px }
  }
</style>
